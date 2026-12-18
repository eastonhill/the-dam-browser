//! Out-of-line `extern "C"` Rust helpers invoked by JIT-compiled code for slow paths,
//! GC safepoints, refcount drops/clones, property/element IC misses, allocations, and calls.

use crate::heap::{ArrayData, Kind, Object};
use crate::interp::{FastPush, MAX_NATIVE_DEPTH};
use crate::jit::abi::{EXIT_BAILOUT, EXIT_THROW, JitCtx};
use crate::value::{Atom, JsStr, Value};

#[inline(always)]
unsafe fn finish_result(c: &mut JitCtx, r: Result<(), Value>) -> u32 {
    unsafe { c.refresh_from_rt() };
    match r {
        Ok(()) => 0,
        Err(e) => {
            c.exit_kind = EXIT_THROW;
            c.thrown = Some(e);
            1
        }
    }
}

/// Grows `heap.val_stack` so at least `needed` spare slots are available, then refreshes `ctx`.
pub unsafe extern "C" fn jit_grow_val_stack(ctx: *mut JitCtx, needed: usize) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    let cap = rt.heap.val_stack.capacity();
    rt.heap.val_stack.reserve(cap.max(needed).max(16));
    unsafe { c.refresh_from_rt() };
}

/// Drops an overwritten `Value` (or `Option<Value>`) in-place when its tag is `String` or `BigInt`,
/// leaving `Undefined` in the slot so the caller can overwrite it without leaking `Rc`.
pub unsafe extern "C" fn jit_drop_slot(slot: *mut Value) {
    unsafe {
        std::ptr::drop_in_place(slot);
        slot.write(Value::Undefined);
    }
}

/// Pushes a cloned `Value` (used for `String` / `BigInt` where `Rc` refcount must be incremented).
pub unsafe extern "C" fn jit_push_clone(ctx: *mut JitCtx, src: *const Value) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    let v = unsafe { (*src).clone() };
    rt.heap.val_stack.push(v);
    unsafe { c.refresh_from_rt() };
}

/// Runs a VM safepoint (step budget, interrupt, deadline, profiler, GC) at loop back-edges or calls.
/// Returns `0` on success, `1` if execution threw or was terminated.
pub unsafe extern "C" fn jit_safepoint(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let tbase = c.tbase;
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc;
    }
    if rt.temp_roots.len() > tbase {
        rt.temp_roots.truncate(tbase);
    }
    match rt.jit_safepoint_inner(tbase) {
        Ok(()) => {
            unsafe { c.refresh_from_rt() };
            c.tick = if c.has_steps != 0 { 1 } else { 256 };
            0
        }
        Err(e) => {
            unsafe { c.refresh_from_rt() };
            c.exit_kind = EXIT_THROW;
            c.thrown = Some(e);
            1
        }
    }
}

/// JS `ToInt32` for out-of-range / NaN / Infinity floats.
pub extern "C" fn jit_to_int32(x: f64) -> i32 {
    crate::numconv::to_int32(x)
}

/// JS `ToUint32` for out-of-range / NaN / Infinity floats.
pub extern "C" fn jit_to_uint32(x: f64) -> u32 {
    crate::numconv::to_uint32(x)
}

/// JS `%` (`js_mod`) helper.
pub extern "C" fn jit_js_mod(a: f64, b: f64) -> f64 {
    crate::interp::js_mod(a, b)
}

/// Throws a TDZ `ReferenceError` for an uninitialized `let`/`const` register.
pub unsafe extern "C" fn jit_throw_tdz(ctx: *mut JitCtx, pc: usize, name: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc;
    }
    let err = rt.jit_throw_tdz_inner(name);
    unsafe { c.refresh_from_rt() };
    c.exit_kind = EXIT_THROW;
    c.thrown = Some(err);
    1
}

/// Fast `string + number` concatenation without `ToPrimitive` / `String` heap allocation.
#[inline]
fn add_str_num_fast(x: &JsStr, n: f64) -> Option<JsStr> {
    let xlen = x.len();
    if xlen < 64 {
        // Fast non-negative u32 path (covers `"k" + (i % 5000)`, `"n" + i`, etc.):
        // writes prefix + digits directly into a recycled inline `StrInner` buffer.
        if n >= 0.0 && n < 4_294_967_296.0 {
            let v = n as u32;
            if v as f64 == n {
                return Some(JsStr::from_prefix_u32(x.as_slice(), v));
            }
        }
        let (digits, i) = crate::numconv::int_units(n)?;
        let digits = &digits[i..];
        let mut buf = [0u16; 80];
        let len = xlen + digits.len();
        buf[..xlen].copy_from_slice(x.as_slice());
        buf[xlen..len].copy_from_slice(digits);
        Some(JsStr::from_slice(&buf[..len]))
    } else if n >= 0.0 && n <= 9.0 && (n as usize) as f64 == n {
        Some(JsStr::concat(x, &JsStr::ascii_digit(n as usize)))
    } else {
        let (digits, i) = crate::numconv::int_units(n)?;
        Some(JsStr::concat(x, &JsStr::from_slice(&digits[i..])))
    }
}

/// Slow path for `Op::Add` (string concatenation, object conversion, BigInt).
pub unsafe extern "C" fn jit_add_slow(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    // Zero-sync fast path for short `string + number` and `string + string` (never allocates heap objects/envs or grows val_stack).
    if c.val_len >= c.stack_base + 2 {
        let a_ptr = unsafe { c.val_ptr.add(c.val_len - 2) };
        let b_ptr = unsafe { c.val_ptr.add(c.val_len - 1) };
        match (unsafe { &*a_ptr }, unsafe { &*b_ptr }) {
            (Value::String(x), Value::Number(n)) if x.len() < 64 => {
                let max_len = unsafe { (*c.rt).max_str_len };
                if let Some(s) = add_str_num_fast(x, *n) {
                    if s.len() <= max_len {
                        // Replace `a` in place (drops old `JsStr`); `b` is `Number` (no drop needed).
                        unsafe {
                            *a_ptr = Value::String(s);
                        }
                        c.val_len -= 1;
                        return 0;
                    }
                }
            }
            (Value::String(x), Value::String(y)) => {
                let max_len = unsafe { (*c.rt).max_str_len };
                if x.len().checked_add(y.len()).is_some_and(|n| n <= max_len) {
                    let s = JsStr::concat(x, y);
                    unsafe {
                        *a_ptr = Value::String(s);
                        std::ptr::drop_in_place(b_ptr);
                    }
                    c.val_len -= 1;
                    return 0;
                }
            }
            _ => {}
        }
    }
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let b = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let a = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let r = match (&a, &b) {
            (Value::Number(x), Value::Number(y)) => Value::Number(x + y),
            (Value::String(x), Value::Number(n)) => {
                if let Some(s) = add_str_num_fast(x, *n) {
                    if s.len() > rt.max_str_len {
                        return Err(rt.range_error("Invalid string length"));
                    }
                    Value::String(s)
                } else {
                    rt.add_slow(&a, &b)?
                }
            }
            (Value::String(x), Value::String(y)) => {
                if x.len() + y.len() > rt.max_str_len {
                    return Err(rt.range_error("Invalid string length"));
                }
                Value::String(JsStr::concat(x, y))
            }
            _ => rt.add_slow(&a, &b)?,
        };
        rt.heap.val_stack.fpush(r);
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Fused slow path for `Op::Add` followed immediately by `Op::SetReg(dst)` or `Op::SetRegChecked { slot: dst, name }`.
/// Enables O(1) amortized in-place string append (`s += ...`) when `reg[dst]` is the sole owner of `s`.
pub unsafe extern "C" fn jit_add_into_reg(ctx: *mut JitCtx, pc: usize, dst: u32, check_name: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    let rb = c.reg_base;
    let ridx = rb + dst as usize;
    // Zero-sync fast path: pop `a, b` directly from JIT val_stack and mutate `regs[dst]` in place.
    let reg_len = unsafe { (*c.rt).heap.reg_stack.len() };
    if c.val_len >= c.stack_base + 2 && ridx < reg_len {
        let a_ptr = unsafe { c.val_ptr.add(c.val_len - 2) };
        let b_ptr = unsafe { c.val_ptr.add(c.val_len - 1) };
        let reg_slot = unsafe { &mut *c.regs_ptr.add(dst as usize) };
        if check_name == u32::MAX || reg_slot.is_some() {
            match (unsafe { &*a_ptr }, unsafe { &*b_ptr }) {
                (Value::Number(x), Value::Number(y)) => {
                    *reg_slot = Some(Value::Number(*x + *y));
                    c.val_len -= 2;
                    return 0;
                }
                (Value::String(x), Value::Number(n)) => {
                    let n = *n;
                    let max_len = unsafe { (*c.rt).max_str_len };
                    if n >= 0.0 && n <= 9.0 && (n as u32) as f64 == n {
                        if x.len() + 1 <= max_len {
                            if let Some(Value::String(r)) = reg_slot {
                                if x.ptr_eq(r) {
                                    // Drop stack reference first so `r`'s strong_count drops 2 -> 1.
                                    c.val_len -= 2;
                                    unsafe { std::ptr::drop_in_place(a_ptr) };
                                    r.push_unit_in_place((b'0' + n as u8) as u16);
                                    return 0;
                                }
                            }
                            let x = unsafe {
                                c.val_len -= 2;
                                match a_ptr.read() {
                                    Value::String(s) => s,
                                    _ => unreachable!(),
                                }
                            };
                            *reg_slot = Some(Value::String(x.append_units_owned(&[(b'0' + n as u8) as u16])));
                            return 0;
                        }
                    } else if let Some((digits, i)) = crate::numconv::int_units(n) {
                        let ds = &digits[i..];
                        if x.len() + ds.len() <= max_len {
                            if let Some(Value::String(r)) = reg_slot {
                                if x.ptr_eq(r) {
                                    c.val_len -= 2;
                                    unsafe { std::ptr::drop_in_place(a_ptr) };
                                    r.push_units_in_place(ds);
                                    return 0;
                                }
                            }
                            let x = unsafe {
                                c.val_len -= 2;
                                match a_ptr.read() {
                                    Value::String(s) => s,
                                    _ => unreachable!(),
                                }
                            };
                            *reg_slot = Some(Value::String(x.append_units_owned(ds)));
                            return 0;
                        }
                    }
                }
                (Value::String(x), Value::String(y)) => {
                    let max_len = unsafe { (*c.rt).max_str_len };
                    if x.len() + y.len() <= max_len {
                        let aliased_a = matches!(reg_slot, Some(Value::String(r)) if x.ptr_eq(r));
                        if aliased_a && !x.ptr_eq(y) {
                            let y_owned = unsafe {
                                c.val_len -= 2;
                                std::ptr::drop_in_place(a_ptr);
                                match b_ptr.read() {
                                    Value::String(s) => s,
                                    _ => unreachable!(),
                                }
                            };
                            if let Some(Value::String(r)) = reg_slot {
                                r.push_units_in_place(y_owned.as_slice());
                            }
                            return 0;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 2;
    }
    let res = (|| -> Result<(), Value> {
        let b = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let a = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let ridx = rb + dst as usize;
        if check_name != u32::MAX && rt.heap.reg_stack.get(ridx).is_none_or(|s| s.is_none()) {
            return Err(rt.jit_throw_tdz_inner(check_name));
        }
        match (a, b) {
            (Value::Number(x), Value::Number(y)) => {
                if let Some(slot) = rt.heap.reg_stack.get_mut(ridx) {
                    *slot = Some(Value::Number(x + y));
                }
            }
            (Value::String(x), Value::Number(n)) => {
                // Single-digit 0..9 or integer fast path with unique-owner in-place append.
                let is_alias = matches!(rt.heap.reg_stack.get(ridx), Some(Some(Value::String(r))) if x.ptr_eq(r));
                if n >= 0.0 && n <= 9.0 && (n as u32) as f64 == n {
                    if x.len() + 1 > rt.max_str_len {
                        return Err(rt.range_error("Invalid string length"));
                    }
                    if is_alias {
                        rt.heap.reg_stack[ridx] = Some(Value::Undefined);
                    }
                    let u = (b'0' + n as u8) as u16;
                    let out = x.append_units_owned(&[u]);
                    if let Some(slot) = rt.heap.reg_stack.get_mut(ridx) {
                        *slot = Some(Value::String(out));
                    }
                } else if let Some((digits, i)) = crate::numconv::int_units(n) {
                    let ds = &digits[i..];
                    if x.len() + ds.len() > rt.max_str_len {
                        return Err(rt.range_error("Invalid string length"));
                    }
                    if is_alias {
                        rt.heap.reg_stack[ridx] = Some(Value::Undefined);
                    }
                    let out = x.append_units_owned(ds);
                    if let Some(slot) = rt.heap.reg_stack.get_mut(ridx) {
                        *slot = Some(Value::String(out));
                    }
                } else {
                    let s = crate::numconv::num_to_string(n);
                    if x.len() + s.len() > rt.max_str_len {
                        return Err(rt.range_error("Invalid string length"));
                    }
                    if is_alias {
                        rt.heap.reg_stack[ridx] = Some(Value::Undefined);
                    }
                    let out = JsStr::concat_owned(x, &JsStr::new(&s));
                    if let Some(slot) = rt.heap.reg_stack.get_mut(ridx) {
                        *slot = Some(Value::String(out));
                    }
                }
            }
            (Value::String(x), Value::String(y)) => {
                if x.len() + y.len() > rt.max_str_len {
                    return Err(rt.range_error("Invalid string length"));
                }
                let is_alias = matches!(rt.heap.reg_stack.get(ridx), Some(Some(Value::String(r))) if x.ptr_eq(r));
                if is_alias && !x.ptr_eq(&y) {
                    rt.heap.reg_stack[ridx] = Some(Value::Undefined);
                }
                let out = JsStr::concat_owned(x, &y);
                if let Some(slot) = rt.heap.reg_stack.get_mut(ridx) {
                    *slot = Some(Value::String(out));
                }
            }
            (a, b) => {
                let r = rt.add_slow(&a, &b)?;
                if let Some(slot) = rt.heap.reg_stack.get_mut(ridx) {
                    *slot = Some(r);
                }
            }
        }
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Zero-allocation fast path for `s += prefix + i` (fused `ArithTR { b }` (`Add`) + `Add` + `SetReg(dst)`).
/// Returns `0` if handled in place (caller jumps to `pc + 5`); returns `1` without touching state to fall back.
pub unsafe extern "C" fn jit_str_append_prefix_num(
    ctx: *mut JitCtx,
    b_slot: u32,
    dst: u32,
    check_name: u32,
) -> u32 {
    let c = unsafe { &mut *ctx };
    let rb = c.reg_base;
    let reg_len = unsafe { (*c.rt).heap.reg_stack.len() };
    let ridx_b = rb + b_slot as usize;
    let ridx_dst = rb + dst as usize;
    if c.val_len < c.stack_base + 2 || ridx_b >= reg_len || ridx_dst >= reg_len {
        return 1;
    }
    let b_num = match unsafe { &*c.regs_ptr.add(b_slot as usize) } {
        Some(Value::Number(n)) => *n,
        _ => return 1,
    };
    let a_ptr = unsafe { c.val_ptr.add(c.val_len - 2) };
    let p_ptr = unsafe { c.val_ptr.add(c.val_len - 1) };
    let dst_reg = unsafe { &mut *c.regs_ptr.add(dst as usize) };
    if check_name != u32::MAX && dst_reg.is_none() {
        return 1;
    }
    let (Value::String(s_val), Value::String(prefix_val)) = (unsafe { &*a_ptr }, unsafe { &*p_ptr }) else {
        return 1;
    };
    let plen = prefix_val.len();
    if plen > 32 {
        return 1;
    }
    let Some((digits, di)) = crate::numconv::int_units(b_num) else {
        return 1;
    };
    let ds = &digits[di..];
    let add_len = plen + ds.len();
    let max_len = unsafe { (*c.rt).max_str_len };
    if s_val.len().checked_add(add_len).is_none_or(|n| n > max_len) {
        return 1;
    }
    let mut buf = [0u16; 64];
    buf[..plen].copy_from_slice(prefix_val.as_slice());
    buf[plen..add_len].copy_from_slice(ds);
    let aliased = matches!(dst_reg, Some(Value::String(r)) if s_val.ptr_eq(r));
    if aliased {
        // Drop stack references first so `r`'s strong_count drops 2 -> 1 for in-place append.
        c.val_len -= 2;
        unsafe {
            std::ptr::drop_in_place(a_ptr);
            std::ptr::drop_in_place(p_ptr);
        }
        if let Some(Value::String(r)) = dst_reg {
            r.push_units_in_place(&buf[..add_len]);
        }
        return 0;
    }
    let s_owned = unsafe {
        c.val_len -= 2;
        std::ptr::drop_in_place(p_ptr);
        match a_ptr.read() {
            Value::String(s) => s,
            _ => unreachable!(),
        }
    };
    *dst_reg = Some(Value::String(s_owned.append_units_owned(&buf[..add_len])));
    0
}

/// Zero-stack, zero-refcount fast path for `s += 'prefix' + i` (fused `GetReg(s)` + `Const(ci)` +
/// `ArithTR { b }` + `Add` + `Add` + `SetReg(s)`).
/// Returns `0` if handled in place (caller jumps to `pc + 7`); returns `1` without touching state to fall back.
pub unsafe extern "C" fn jit_str_append_reg_prefix_num(
    ctx: *mut JitCtx,
    s_slot: u32,
    const_idx: u32,
    b_slot: u32,
) -> u32 {
    let c = unsafe { &*ctx };
    let b_num = match unsafe { &*c.regs_ptr.add(b_slot as usize) } {
        Some(Value::Number(n)) => *n,
        _ => return 1,
    };
    if !(b_num >= 0.0 && b_num <= u32::MAX as f64) {
        return 1;
    }
    let v = b_num as u32;
    if v as f64 != b_num {
        return 1;
    }
    let Value::String(prefix) = (unsafe { &*c.consts_ptr.add(const_idx as usize) }) else {
        return 1;
    };
    let Some(Value::String(dst)) = (unsafe { &mut *c.regs_ptr.add(s_slot as usize) }) else {
        return 1;
    };
    let max_len = unsafe { (*c.rt).max_str_len };
    if dst.len().saturating_add(prefix.len()).saturating_add(10) > max_len {
        return 1;
    }
    dst.push_prefix_u32_in_place(prefix.as_slice(), v);
    0
}

/// Slow path for `Op::GetProp(ic)`: pops receiver, resolves via IC (filling IC + running getters), pushes value.
pub unsafe extern "C" fn jit_get_prop_slow(ctx: *mut JitCtx, pc: usize, ic: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    // Zero-sync fast path for prototype-chain / polymorphic data IC hits.
    if c.val_len > c.stack_base {
        let top = unsafe { &mut *c.val_ptr.add(c.val_len - 1) };
        if let Value::Object(o) = *top {
            let rt = unsafe { &*c.rt };
            let e = unsafe { &*c.ics_ptr.add(ic as usize) };
            if let Some(v) = crate::interp::Runtime::ic_hit(&rt.heap, e, o) {
                unsafe { std::ptr::write(top, v.clone()) };
                return 0;
            }
        }
    }
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let base_v = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let v = rt.get_ic_inner(&base_v, ic, false)?.unwrap_or(Value::Undefined);
        rt.heap.val_stack.fpush(v);
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Slow path for `Op::GetRegProp` / `Op::GetRegCheckedProp`: reads reg `slot`, resolves via IC, pushes value.
pub unsafe extern "C" fn jit_get_reg_prop_slow(ctx: *mut JitCtx, pc: usize, slot: u32, ic: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    // Zero-sync fast path for prototype-chain / polymorphic data IC hits.
    if c.val_len < c.val_cap {
        if let Some(Value::Object(o)) = unsafe { &*c.regs_ptr.add(slot as usize) } {
            let o = *o;
            let rt = unsafe { &*c.rt };
            let e = unsafe { &*c.ics_ptr.add(ic as usize) };
            if let Some(v) = crate::interp::Runtime::ic_hit(&rt.heap, e, o) {
                unsafe { std::ptr::write(c.val_ptr.add(c.val_len), v.clone()) };
                c.val_len += 1;
                return 0;
            }
        }
    }
    let rb = c.reg_base;
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let base_v = rt.heap.reg_stack.get(rb + slot as usize).and_then(|s| s.clone()).unwrap_or(Value::Undefined);
        let v = rt.get_ic_inner(&base_v, ic, false)?.unwrap_or(Value::Undefined);
        rt.heap.val_stack.fpush(v);
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Slow path for `Op::SetProp(ic)` (`keep = 1`) and `Op::SetPropPop(ic)` (`keep = 0`).
pub unsafe extern "C" fn jit_set_prop_slow(ctx: *mut JitCtx, pc: usize, ic: u32, keep: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let v = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let base_v = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        if keep != 0 {
            rt.set_ic(&base_v, ic, v.clone())?;
            rt.heap.val_stack.fpush(v);
        } else {
            rt.set_ic(&base_v, ic, v)?;
        }
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Slow path for `Op::GetMethod(ic)`: pops receiver, resolves method synchronously, pushes `[fn, receiver]`.
pub unsafe extern "C" fn jit_get_method_slow(ctx: *mut JitCtx, pc: usize, ic: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    // Zero-sync fast path for prototype-chain / polymorphic data IC hits.
    if c.val_len > c.stack_base && c.val_len < c.val_cap {
        let top = unsafe { &mut *c.val_ptr.add(c.val_len - 1) };
        if let Value::Object(o) = *top {
            let rt = unsafe { &*c.rt };
            let e = unsafe { &*c.ics_ptr.add(ic as usize) };
            if let Some(v) = crate::interp::Runtime::ic_hit(&rt.heap, e, o) {
                unsafe {
                    std::ptr::write(top, v.clone());
                    std::ptr::write(c.val_ptr.add(c.val_len), Value::Object(o));
                }
                c.val_len += 1;
                return 0;
            }
        }
    }
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let base_v = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        rt.keep(&base_v);
        let v = rt.get_ic_inner(&base_v, ic, false)?.unwrap_or(Value::Undefined);
        rt.heap.val_stack.fpush(v);
        rt.heap.val_stack.fpush(base_v);
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Slow path for `Op::GetElem`: pops `key`, pops `base`, pushes `base[key]`.
pub unsafe extern "C" fn jit_get_elem_slow(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let key = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let base_v = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        if base_v.is_nullish() {
            let d = match &key {
                Value::String(k) => k.to_rust_string(),
                other => rt.describe(other),
            };
            let what = if base_v.is_null() { "null" } else { "undefined" };
            return Err(rt.type_error(&format!("Cannot read properties of {} (reading '{}')", what, d)));
        }
        let k = rt.to_property_key(&key)?;
        let v = rt.get_v(&base_v, k)?;
        rt.heap.val_stack.fpush(v);
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Slow path for `Op::SetElem` (`keep = 1`) and `Op::SetElemPop` (`keep = 0`).
pub unsafe extern "C" fn jit_set_elem_slow(ctx: *mut JitCtx, pc: usize, keep: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let v = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let key = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let base_v = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        if base_v.is_nullish() {
            let d = rt.describe(&key);
            let what = if base_v.is_null() { "null" } else { "undefined" };
            return Err(rt.type_error(&format!("Cannot set properties of {} (setting {})", what, d)));
        }
        let strict = rt.frames.last().map(|f| f.code.strict).unwrap_or(false);
        let k = rt.to_property_key(&key)?;
        if keep != 0 {
            rt.set_v(&base_v, k, v.clone(), strict)?;
            rt.heap.val_stack.fpush(v);
        } else {
            rt.set_v(&base_v, k, v, strict)?;
        }
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::GetGlobal(ic)` (`must_exist = 1`) and `Op::GetGlobalOpt(ic)` (`must_exist = 0`).
pub unsafe extern "C" fn jit_get_global(ctx: *mut JitCtx, pc: usize, ic: u32, must_exist: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let v = rt.get_global_ic(ic, must_exist != 0)?;
        rt.heap.val_stack.fpush(v);
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::SetGlobal(name)`.
pub unsafe extern "C" fn jit_set_global(ctx: *mut JitCtx, pc: usize, name: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    let atom = Atom(name);
    // Zero-sync fast path: existing writable data property on plain global object, not shadowed by global_lex.
    if c.val_len > c.stack_base {
        let rt = unsafe { &mut *c.rt };
        if !rt.global_lex.contains_key(&atom) {
            let g_id = rt.global;
            let lex_gen = rt.global_lex_gen;
            let g = rt.heap.get_mut(g_id);
            if !g.has_host_hooks && !matches!(g.kind, Kind::Proxy(_)) {
                if let Some(slot_idx) = g.props.slot_of(crate::value::PropKey::Atom(atom)) {
                    let is_dict = g.props.shaped_token() == 0;
                    let token = g.props.token();
                    if let Some(crate::heap::Prop { slot: crate::heap::Slot::Data(slot), flags }) = g.props.slot_mut(slot_idx) {
                        if *flags & crate::heap::W != 0 {
                            c.val_len -= 1;
                            let v = unsafe { c.val_ptr.add(c.val_len).read() };
                            *slot = v;
                            if is_dict {
                                crate::jit::abi::update_global_set_ic(name, token, lex_gen, slot_idx as u32);
                            }
                            return 0;
                        }
                    }
                }
            }
        }
    }
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let v = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let strict = rt.frames.last().map(|f| f.code.strict).unwrap_or(false);
        rt.set_global(atom, v, strict)?;
        if !rt.global_lex.contains_key(&atom) {
            let g = rt.heap.get(rt.global);
            if !g.has_host_hooks && !matches!(g.kind, Kind::Proxy(_)) && g.props.shaped_token() == 0 {
                if let Some(slot_idx) = g.props.slot_of(crate::value::PropKey::Atom(atom)) {
                    if let Some(crate::heap::Prop { slot: crate::heap::Slot::Data(_), flags }) = g.props.slot(slot_idx) {
                        if *flags & crate::heap::W != 0 {
                            crate::jit::abi::update_global_set_ic(name, g.props.token(), rt.global_lex_gen, slot_idx as u32);
                        }
                    }
                }
            }
        }
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::GetLocal` / `Op::GetLocalChecked`.
pub unsafe extern "C" fn jit_get_local(ctx: *mut JitCtx, pc: usize, hops_slot: u32, check_name: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    let hops = (hops_slot >> 16) as u16;
    let slot = (hops_slot & 0xFFFF) as usize;
    if c.val_len < c.val_cap {
        let rt = unsafe { &*c.rt };
        let e = rt.env_at(hops);
        if let Some(Some(v)) = rt.heap.envs.get(e.0 as usize).and_then(|env| env.slot(slot)) {
            unsafe { std::ptr::write(c.val_ptr.add(c.val_len), v.clone()) };
            c.val_len += 1;
            return 0;
        }
    }
    let rt = unsafe { c.sync_to_rt() };
    let e = rt.env_at(hops);
    let ei = (e.0 as usize).min(rt.heap.envs.len().saturating_sub(1));
    match rt.heap.envs[ei].slot(slot) {
        Some(Some(v)) => {
            let v = v.clone();
            rt.heap.val_stack.fpush(v);
            unsafe { c.refresh_from_rt() };
            0
        }
        _ if check_name == u32::MAX => {
            rt.heap.val_stack.fpush(Value::Undefined);
            unsafe { c.refresh_from_rt() };
            0
        }
        _ => {
            if let Some(f) = rt.frames.last_mut() {
                f.pc = pc + 1;
            }
            let err = rt.jit_throw_tdz_inner(check_name);
            unsafe { c.refresh_from_rt() };
            c.exit_kind = EXIT_THROW;
            c.thrown = Some(err);
            1
        }
    }
}

/// Helper for `Op::SetLocal` / `Op::SetLocalChecked`.
pub unsafe extern "C" fn jit_set_local(ctx: *mut JitCtx, pc: usize, hops_slot: u32, check_name: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    let hops = (hops_slot >> 16) as u16;
    let slot = (hops_slot & 0xFFFF) as usize;
    // Zero-sync fast path: pop value directly and write into existing non-TDZ env slot.
    if c.val_len > c.stack_base {
        let rt = unsafe { &mut *c.rt };
        let e = rt.env_at(hops);
        if let Some(s) = rt.heap.envs.get_mut(e.0 as usize).and_then(|env| env.slot_mut(slot)) {
            if check_name == u32::MAX || s.is_some() {
                c.val_len -= 1;
                let v = unsafe { c.val_ptr.add(c.val_len).read() };
                *s = Some(v);
                return 0;
            }
        }
    }
    let rt = unsafe { c.sync_to_rt() };
    let v = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
    let e = rt.env_at(hops);
    if check_name == u32::MAX {
        if let Some(s) = rt.heap.env_mut(e).slot_mut(slot) {
            *s = Some(v);
        }
        unsafe { c.refresh_from_rt() };
        0
    } else {
        match rt.heap.env_mut(e).slot_mut(slot) {
            Some(s) if s.is_some() => {
                *s = Some(v);
                unsafe { c.refresh_from_rt() };
                0
            }
            _ => {
                if let Some(f) = rt.frames.last_mut() {
                    f.pc = pc + 1;
                }
                let err = rt.jit_throw_tdz_inner(check_name);
                unsafe { c.refresh_from_rt() };
                c.exit_kind = EXIT_THROW;
                c.thrown = Some(err);
                1
            }
        }
    }
}

/// Helper for `Op::NewObject`.
pub unsafe extern "C" fn jit_new_object(ctx: *mut JitCtx) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    let p = rt.intr.object_proto;
    let o = rt.heap.alloc(Object::new(Some(p), Kind::Ordinary));
    rt.heap.val_stack.fpush(Value::Object(o));
    unsafe { c.refresh_from_rt() };
}

/// Helper for `Op::NewObjectShape(idx)`.
pub unsafe extern "C" fn jit_new_object_shape(ctx: *mut JitCtx, idx: u32) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { &mut *c.rt };
    let shape = rt.frames.last().unwrap().code.obj_shapes[idx as usize].clone();
    let n = shape.len();
    // Zero-sync fast path: `n >= 1` so `val_len` shrinks or stays equal (never grows val_stack).
    if n > 0 && c.val_len >= c.stack_base + n {
        let p = rt.intr.object_proto;
        let base = c.val_len - n;
        let o = unsafe { rt.heap.alloc_shaped_from_ptr(p, shape, c.val_ptr.add(base), n) };
        unsafe {
            c.val_ptr.add(base).write(Value::Object(o));
        }
        c.val_len = base + 1;
        c.objs_ptr = rt.heap.objects.as_mut_ptr();
        c.objs_len = rt.heap.objects.len();
        return;
    }
    let rt = unsafe { c.sync_to_rt() };
    let p = rt.intr.object_proto;
    let o = rt.heap.alloc_shaped_pop(p, shape, n);
    rt.heap.val_stack.fpush(Value::Object(o));
    unsafe { c.refresh_from_rt() };
}

/// Helper for `Op::NewArray`.
pub unsafe extern "C" fn jit_new_array(ctx: *mut JitCtx) {
    let c = unsafe { &mut *ctx };
    if c.val_len < c.val_cap {
        let rt = unsafe { &mut *c.rt };
        let elems = rt.heap.take_array_elems();
        let p = rt.intr.array_proto;
        let a = rt.heap.alloc(Object::new(Some(p), Kind::Array(ArrayData { elems, len: 0, len_writable: true, sparse: 0 })));
        unsafe {
            c.val_ptr.add(c.val_len).write(Value::Object(a));
        }
        c.val_len += 1;
        c.objs_ptr = rt.heap.objects.as_mut_ptr();
        c.objs_len = rt.heap.objects.len();
        return;
    }
    let rt = unsafe { c.sync_to_rt() };
    let elems = rt.heap.take_array_elems();
    let p = rt.intr.array_proto;
    let a = rt.heap.alloc(Object::new(Some(p), Kind::Array(ArrayData { elems, len: 0, len_writable: true, sparse: 0 })));
    rt.heap.val_stack.fpush(Value::Object(a));
    unsafe { c.refresh_from_rt() };
}

/// Helper for fused `Op::NewArray` + `count` pairs of `(Op::Const(_), Op::ArrayPush)`.
/// `packed` = `(start_pc << 8) | count`.
pub unsafe extern "C" fn jit_new_array_consts(ctx: *mut JitCtx, packed: u64) {
    let c = unsafe { &mut *ctx };
    let count = (packed & 0xFF) as usize;
    let start_pc = (packed >> 8) as usize;
    if c.val_len < c.val_cap {
        let rt = unsafe { &mut *c.rt };
        let mut elems = rt.heap.take_array_elems();
        if elems.capacity() < count {
            elems.reserve_exact(count);
        }
        {
            let f = rt.frames.last().unwrap();
            let ops = &f.code.ops;
            let consts = &f.code.consts;
            let dp = elems.as_mut_ptr();
            let mut n = 0usize;
            for j in 0..count {
                if let crate::bytecode::Op::Const(ci) = ops[start_pc + 1 + j * 2] {
                    unsafe { dp.add(n).write(Some(consts[ci as usize].clone())) };
                    n += 1;
                }
            }
            unsafe { elems.set_len(n) };
        }
        let len = elems.len() as u32;
        let p = rt.intr.array_proto;
        let a = rt.heap.alloc_array(p, elems, len);
        unsafe {
            c.val_ptr.add(c.val_len).write(Value::Object(a));
        }
        c.val_len += 1;
        c.objs_ptr = rt.heap.objects.as_mut_ptr();
        c.objs_len = rt.heap.objects.len();
        return;
    }
    let rt = unsafe { c.sync_to_rt() };
    let mut elems = rt.heap.take_array_elems();
    if elems.capacity() < count {
        elems.reserve_exact(count);
    }
    {
        let f = rt.frames.last().unwrap();
        let ops = &f.code.ops;
        let consts = &f.code.consts;
        for j in 0..count {
            if let crate::bytecode::Op::Const(ci) = ops[start_pc + 1 + j * 2] {
                elems.push(Some(consts[ci as usize].clone()));
            }
        }
    }
    let len = elems.len() as u32;
    let p = rt.intr.array_proto;
    let a = rt.heap.alloc_array(p, elems, len);
    rt.heap.val_stack.fpush(Value::Object(a));
    unsafe { c.refresh_from_rt() };
}

/// Helper for `Op::ArrayPush` (`keep = 0`) and `Op::ArrayPushKeep` (`keep = 1`).
pub unsafe extern "C" fn jit_array_push(ctx: *mut JitCtx, keep: u32) {
    let c = unsafe { &mut *ctx };
    if keep == 0 && c.val_len >= c.stack_base + 2 {
        let rt = unsafe { &mut *c.rt };
        let arr_slot = unsafe { &*c.val_ptr.add(c.val_len - 2) };
        if let Value::Object(a) = *arr_slot {
            if let Kind::Array(ad) = &mut rt.heap.get_mut(a).kind {
                let v = unsafe { c.val_ptr.add(c.val_len - 1).read() };
                c.val_len -= 1;
                while ad.elems.len() < ad.len as usize {
                    ad.elems.push(None);
                }
                ad.elems.push(Some(v));
                ad.len += 1;
                rt.heap.bytes += 16;
                return;
            }
        }
    }
    let rt = unsafe { c.sync_to_rt() };
    let v = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
    let mut pushed_keep = None;
    if let Some(&Value::Object(a)) = rt.heap.val_stack.last() {
        if let Kind::Array(ad) = &mut rt.heap.get_mut(a).kind {
            while ad.elems.len() < ad.len as usize {
                ad.elems.push(None);
            }
            if keep != 0 {
                ad.elems.push(Some(v.clone()));
                pushed_keep = Some(v);
            } else {
                ad.elems.push(Some(v));
            }
            ad.len += 1;
            rt.heap.bytes += 16;
        }
    }
    if let Some(kv) = pushed_keep {
        rt.heap.val_stack.fpush(kv);
    }
    unsafe { c.refresh_from_rt() };
}

/// Helper for `Op::CopyEnv`.
pub unsafe extern "C" fn jit_copy_env(ctx: *mut JitCtx) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { &mut *c.rt };
    let e = rt.frames.last().unwrap().env;
    let n = rt.heap.clone_env(e);
    rt.frames.last_mut().unwrap().env = n;
    c.cur_env = n.0;
    c.envs_ptr = rt.heap.envs.as_mut_ptr();
    c.envs_len = rt.heap.envs.len();
}

/// Helper for `Op::GetIter`: pops iterable, pushes iterator record; returns `0` or `1` (throw).
pub unsafe extern "C" fn jit_get_iter(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let v = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
    match rt.get_iterator(&v) {
        Ok(rec) => {
            rt.heap.val_stack.fpush(Value::Object(rec));
            unsafe { c.refresh_from_rt() };
            0
        }
        Err(e) => {
            unsafe { c.refresh_from_rt() };
            c.exit_kind = EXIT_THROW;
            c.thrown = Some(e);
            1
        }
    }
}

/// Helper for `Op::IterClose`: pops iterator record and closes it; returns `0` or `1` (throw).
pub unsafe extern "C" fn jit_iter_close(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    if let Some(Value::Object(rec)) = rt.heap.val_stack.pop() {
        if let Err(e) = rt.iter_close(rec) {
            unsafe { c.refresh_from_rt() };
            c.exit_kind = EXIT_THROW;
            c.thrown = Some(e);
            return 1;
        }
    }
    unsafe { c.refresh_from_rt() };
    0
}

/// Helper for `Op::PushIterClose` (zero-sync: never allocates or triggers GC).
pub unsafe extern "C" fn jit_push_iter_close(ctx: *mut JitCtx) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { &mut *c.rt };
    let (stack_base, env) = match rt.frames.last() {
        Some(f) => (f.stack_base as usize, f.env),
        None => return,
    };
    let h = crate::interp::HandlerRec {
        kind: crate::interp::HKind::IterClose,
        pc: 0,
        stack_len: c.val_len.saturating_sub(stack_base) as u32,
        env,
    };
    rt.heap.handler_stack.push(h);
}

/// Helper for `Op::PushCatch(target)` (zero-sync: never allocates or triggers GC).
pub unsafe extern "C" fn jit_push_catch(ctx: *mut JitCtx, target: u64) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { &mut *c.rt };
    let (stack_base, env) = match rt.frames.last() {
        Some(f) => (f.stack_base as usize, f.env),
        None => return,
    };
    let h = crate::interp::HandlerRec {
        kind: crate::interp::HKind::Catch,
        pc: target as u32,
        stack_len: c.val_len.saturating_sub(stack_base) as u32,
        env,
    };
    rt.heap.handler_stack.push(h);
}

/// Helper for `Op::PushFinally(target)` (zero-sync: never allocates or triggers GC).
pub unsafe extern "C" fn jit_push_finally(ctx: *mut JitCtx, target: u64) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { &mut *c.rt };
    let (stack_base, env) = match rt.frames.last() {
        Some(f) => (f.stack_base as usize, f.env),
        None => return,
    };
    let h = crate::interp::HandlerRec {
        kind: crate::interp::HKind::Finally,
        pc: target as u32,
        stack_len: c.val_len.saturating_sub(stack_base) as u32,
        env,
    };
    rt.heap.handler_stack.push(h);
}

/// Helper for `Op::EndFinally`.
pub unsafe extern "C" fn jit_end_finally(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let kind = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
    let payload = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
    let res = if matches!(kind, Value::Number(n) if n == 1.0) {
        Err(payload)
    } else {
        Ok(())
    };
    unsafe { finish_result(c, res) }
}

/// Helper for non-numeric `Op::StrictEq` (`negate = 0`) and `Op::StrictNe` (`negate = 1`).
pub unsafe extern "C" fn jit_strict_eq(ctx: *mut JitCtx, negate: u64) {
    let c = unsafe { &mut *ctx };
    if c.val_len >= c.stack_base + 2 {
        let p = unsafe { c.val_ptr.add(c.val_len - 2) };
        let a = unsafe { p.read() };
        let b = unsafe { p.add(1).read() };
        let eq = crate::interp::Runtime::strict_equals(&a, &b);
        drop(a);
        drop(b);
        unsafe { p.write(Value::Bool(if negate != 0 { !eq } else { eq })) };
        c.val_len -= 1;
        return;
    }
    let rt = unsafe { c.sync_to_rt() };
    let b = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
    let a = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
    let eq = crate::interp::Runtime::strict_equals(&a, &b);
    rt.heap.val_stack.fpush(Value::Bool(if negate != 0 { !eq } else { eq }));
    unsafe { c.refresh_from_rt() };
}

/// Helper for non-numeric `Op::JumpIfNotCmp { cmp, target }`.
/// Pushes `Value::Bool(r)` where `r == false` triggers the jump to `target`.
pub unsafe extern "C" fn jit_jump_if_not_cmp(ctx: *mut JitCtx, pc: usize, cmp: u64) -> u32 {
    let c = unsafe { &mut *ctx };
    if cmp >= 4 && c.val_len >= c.stack_base + 2 {
        let p = unsafe { c.val_ptr.add(c.val_len - 2) };
        let a = unsafe { p.read() };
        let b = unsafe { p.add(1).read() };
        let eq = crate::interp::Runtime::strict_equals(&a, &b);
        drop(a);
        drop(b);
        let r = if cmp == 4 { eq } else { !eq };
        unsafe { p.write(Value::Bool(r)) };
        c.val_len -= 1;
        return 0;
    }
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let b = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let a = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let r = match cmp {
            0 => rt.less_than(&a, &b, true)? == Some(true),
            1 => rt.less_than(&b, &a, false)? == Some(true),
            2 => rt.less_than(&b, &a, false)? == Some(false),
            3 => rt.less_than(&a, &b, true)? == Some(false),
            4 => crate::interp::Runtime::strict_equals(&a, &b),
            _ => !crate::interp::Runtime::strict_equals(&a, &b),
        };
        rt.heap.val_stack.fpush(Value::Bool(r));
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for non-numeric `Op::Eq` (`negate = 0`) and `Op::Ne` (`negate = 1`).
pub unsafe extern "C" fn jit_abstract_eq(ctx: *mut JitCtx, pc: usize, negate: u64) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let b = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let a = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let fast = match (&a, &b) {
            (Value::Undefined | Value::Null, Value::Undefined | Value::Null) => Some(true),
            (Value::Undefined | Value::Null, Value::Number(_) | Value::String(_) | Value::Bool(_))
            | (Value::Number(_) | Value::String(_) | Value::Bool(_), Value::Undefined | Value::Null) => Some(false),
            (Value::String(x), Value::String(y)) => Some(x == y),
            (Value::Bool(x), Value::Bool(y)) => Some(x == y),
            _ => None,
        };
        let eq = match fast {
            Some(r) => r,
            None => rt.loose_equals(&a, &b)?,
        };
        rt.heap.val_stack.fpush(Value::Bool(if negate != 0 { !eq } else { eq }));
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::TypeOf`.
pub unsafe extern "C" fn jit_typeof(ctx: *mut JitCtx) {
    let c = unsafe { &mut *ctx };
    if c.val_len > c.stack_base {
        let top = unsafe { c.val_ptr.add(c.val_len - 1) };
        let a = unsafe { top.read() };
        let rt = unsafe { &*c.rt };
        let s = rt.type_of_value(&a);
        drop(a);
        unsafe { top.write(s) };
        return;
    }
    let rt = unsafe { c.sync_to_rt() };
    let a = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
    let s = rt.type_of_value(&a);
    rt.heap.val_stack.fpush(s);
    unsafe { c.refresh_from_rt() };
}

/// Helper for `Op::InstanceOf`.
pub unsafe extern "C" fn jit_instanceof(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let b = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let a = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let r = rt.instance_of(&a, &b)?;
        rt.heap.val_stack.fpush(Value::Bool(r));
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::In`.
pub unsafe extern "C" fn jit_in_op(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let b = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let a = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let o = match b {
            Value::Object(o) => o,
            _ => {
                let raw = |rt: &crate::interp::Runtime, v: &Value| match v {
                    Value::String(t) => t.to_rust_string(),
                    other => rt.describe(other),
                };
                let (k, d) = (raw(rt, &a), raw(rt, &b));
                return Err(rt.type_error(&format!("Cannot use 'in' operator to search for '{k}' in {d}")));
            }
        };
        let k = rt.to_property_key(&a)?;
        let r = rt.has_property(o, k)?;
        rt.heap.val_stack.fpush(Value::Bool(r));
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::PopHandler` (zero-sync: never allocates or triggers GC).
pub unsafe extern "C" fn jit_pop_handler(ctx: *mut JitCtx) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { &mut *c.rt };
    let hb = rt.frames.last().map(|f| f.handler_base as usize).unwrap_or(0);
    if rt.heap.handler_stack.len() > hb {
        rt.heap.handler_stack.pop();
    }
}

/// Helper for `Op::GetLocalProp { hops, slot, name: ic }`.
/// `hops_slot` packs `hops as u64 | ((slot as u64) << 16)`.
pub unsafe extern "C" fn jit_get_local_prop(ctx: *mut JitCtx, pc: usize, hops_slot: u64, ic: u64) -> u32 {
    let c = unsafe { &mut *ctx };
    let hops = (hops_slot & 0xffff) as u16;
    let slot = ((hops_slot >> 16) & 0xffff) as u16;
    let ic = ic as u32;
    if c.val_len < c.val_cap {
        let rt = unsafe { &*c.rt };
        let e_id = rt.env_at(hops);
        if let Some(Some(Value::Object(o))) = rt.heap.envs.get(e_id.0 as usize).and_then(|env| env.slot(slot as usize)) {
            let e = unsafe { &*c.ics_ptr.add(ic as usize) };
            if let Some(v) = crate::interp::Runtime::ic_hit(&rt.heap, e, *o) {
                unsafe { std::ptr::write(c.val_ptr.add(c.val_len), v.clone()) };
                c.val_len += 1;
                return 0;
            }
        }
    }
    let rt = unsafe { c.sync_to_rt() };
    let e_id = rt.env_at(hops);
    let base_v = match rt.heap.env(e_id).slot(slot as usize) {
        Some(Some(v)) => v.clone(),
        _ => Value::Undefined,
    };
    if let Some(e) = rt.frames.last().and_then(|f| f.code.ics.get(ic as usize)) {
        let hit = match &base_v {
            Value::Object(o) => crate::interp::Runtime::ic_hit(&rt.heap, e, *o).cloned(),
            _ => None,
        };
        let hit = match hit {
            None if e.name == crate::interner::atoms::LENGTH => crate::interp::Runtime::fast_length(&rt.heap, &base_v),
            h => h,
        };
        if let Some(v) = hit {
            rt.heap.val_stack.fpush(v);
            unsafe { c.refresh_from_rt() };
            return 0;
        }
    }
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let v = rt.get_ic_inner(&base_v, ic, false)?.unwrap_or(Value::Undefined);
        rt.heap.val_stack.fpush(v);
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::GetLocalCheckedProp { hops, slot, aux }`.
/// `hops_slot_var` packs `hops | (slot << 16) | (var_name << 32)`.
pub unsafe extern "C" fn jit_get_local_checked_prop(ctx: *mut JitCtx, pc: usize, hops_slot_var: u64, ic: u64) -> u32 {
    let c = unsafe { &mut *ctx };
    let hops = (hops_slot_var & 0xffff) as u16;
    let slot = ((hops_slot_var >> 16) & 0xffff) as u16;
    let var = (hops_slot_var >> 32) as u32;
    let ic = ic as u32;
    if c.val_len < c.val_cap {
        let rt = unsafe { &*c.rt };
        let e_id = rt.env_at(hops);
        if let Some(Some(Value::Object(o))) = rt.heap.envs.get(e_id.0 as usize).and_then(|env| env.slot(slot as usize)) {
            let e = unsafe { &*c.ics_ptr.add(ic as usize) };
            if let Some(v) = crate::interp::Runtime::ic_hit(&rt.heap, e, *o) {
                unsafe { std::ptr::write(c.val_ptr.add(c.val_len), v.clone()) };
                c.val_len += 1;
                return 0;
            }
        }
    }
    let rt = unsafe { c.sync_to_rt() };
    let e_id = rt.env_at(hops);
    let base_v = match rt.heap.env(e_id).slot(slot as usize) {
        Some(Some(v)) => v.clone(),
        _ => {
            if let Some(f) = rt.frames.last_mut() {
                f.pc = pc + 1;
            }
            let err = rt.throw_tdz(var);
            return unsafe { finish_result(c, Err(err)) };
        }
    };
    if let Some(e) = rt.frames.last().and_then(|f| f.code.ics.get(ic as usize)) {
        let hit = match &base_v {
            Value::Object(o) => crate::interp::Runtime::ic_hit(&rt.heap, e, *o).cloned(),
            _ => None,
        };
        let hit = match hit {
            None if e.name == crate::interner::atoms::LENGTH => crate::interp::Runtime::fast_length(&rt.heap, &base_v),
            h => h,
        };
        if let Some(v) = hit {
            rt.heap.val_stack.fpush(v);
            unsafe { c.refresh_from_rt() };
            return 0;
        }
    }
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let v = rt.get_ic_inner(&base_v, ic, false)?.unwrap_or(Value::Undefined);
        rt.heap.val_stack.fpush(v);
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::PushEnv(n)`.
pub unsafe extern "C" fn jit_push_env(ctx: *mut JitCtx, n: u64) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(parent) = rt.frames.last().map(|f| f.env) {
        let e = rt.heap.alloc_env(Some(parent), n as usize);
        if let Some(f) = rt.frames.last_mut() {
            f.env = e;
        }
    }
    unsafe { c.refresh_from_rt() };
}

/// Helper for `Op::PopEnv`.
pub unsafe extern "C" fn jit_pop_env(ctx: *mut JitCtx) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(e) = rt.frames.last().map(|f| f.env) {
        if let Some(p) = rt.heap.env(e).parent {
            let free = if let Some(f) = rt.frames.last_mut() {
                f.env = p;
                f.code.env_local && f.func.is_some()
            } else {
                false
            };
            if free {
                rt.heap.free_env(e);
            }
        }
    }
    unsafe { c.refresh_from_rt() };
}

/// Helper for `Op::LoadArg(i)`.
pub unsafe extern "C" fn jit_load_arg(ctx: *mut JitCtx, idx: u64) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    let v = if let Some(f) = rt.frames.last() {
        let i = idx as usize;
        if i < f.argc as usize {
            rt.heap.val_stack[f.arg_base as usize + i].clone()
        } else {
            Value::Undefined
        }
    } else {
        Value::Undefined
    };
    rt.heap.val_stack.fpush(v);
    unsafe { c.refresh_from_rt() };
}

/// Helper for `Op::LoadCallee`.
pub unsafe extern "C" fn jit_load_callee(ctx: *mut JitCtx) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    let v = rt.frames.last().and_then(|f| f.func).map(Value::Object).unwrap_or(Value::Undefined);
    rt.heap.val_stack.fpush(v);
    unsafe { c.refresh_from_rt() };
}

/// Helper for `Op::NewObjectCap(n)`.
pub unsafe extern "C" fn jit_new_object_cap(ctx: *mut JitCtx, n: u64) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    let p = rt.intr.object_proto;
    let o = rt.heap.alloc(Object::new(Some(p), Kind::Ordinary));
    rt.heap.get_mut(o).props.reserve(n as usize);
    rt.heap.val_stack.fpush(Value::Object(o));
    unsafe { c.refresh_from_rt() };
}

/// Helper for `Op::ToPropKey`.
pub unsafe extern "C" fn jit_to_prop_key(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let a = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let r = match &a {
            Value::String(_) | Value::Symbol(_) | Value::Number(_) => a,
            _ => {
                let k = rt.to_property_key(&a)?;
                rt.key_to_value(k)
            }
        };
        rt.heap.val_stack.fpush(r);
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::IterValue`.
pub unsafe extern "C" fn jit_iter_value(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let top = rt.heap.val_stack.last().cloned().unwrap_or(Value::Undefined);
        let v = match top {
            Value::Object(rec) => rt.iter_step(rec)?.unwrap_or(Value::Undefined),
            _ => Value::Undefined,
        };
        rt.heap.val_stack.fpush(v);
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::RestArgs(i)`.
pub unsafe extern "C" fn jit_rest_args(ctx: *mut JitCtx, idx: u64) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    let items: Vec<Value> = if let Some(f) = rt.frames.last() {
        let arg_base = f.arg_base as usize;
        let argc = f.argc as usize;
        let start = (idx as usize).min(argc);
        rt.heap.val_stack[arg_base + start..arg_base + argc].to_vec()
    } else {
        Vec::new()
    };
    let a = rt.new_array_from(items);
    rt.heap.val_stack.fpush(Value::Object(a));
    unsafe { c.refresh_from_rt() };
}

/// Helper for `Op::ArraySpread`.
pub unsafe extern "C" fn jit_array_spread(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let src = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let items = rt.iterate_to_vec(&src)?;
        if let Some(Value::Object(a)) = rt.heap.val_stack.last() {
            let a = *a;
            if let Kind::Array(ad) = &mut rt.heap.get_mut(a).kind {
                while ad.elems.len() < ad.len as usize {
                    ad.elems.push(None);
                }
                ad.len += items.len() as u32;
                ad.elems.extend(items.into_iter().map(Some));
            }
        }
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::CallSpread`: pops `[callee, this, arr]`, invokes `callee`, pushes result.
pub unsafe extern "C" fn jit_call_spread(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let tbase = c.tbase;
    let rt = unsafe { c.sync_to_rt() };
    if rt.native_depth + 16 >= MAX_NATIVE_DEPTH {
        unsafe { c.refresh_from_rt() };
        c.exit_kind = EXIT_BAILOUT;
        c.exit_pc = pc;
        return 1;
    }
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        rt.tick = rt.tick.wrapping_add(1);
        if rt.tick & 0x3ff == 0 || rt.heap.allocated >= rt.heap.threshold || rt.steps_left.is_some() {
            rt.tick = rt.tick.wrapping_sub(1);
            rt.jit_safepoint_inner(tbase)?;
        }
        let arr = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let this = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let callee = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        // Fast path for plain dense array spread into a plain native function (e.g. `canvasNative[name](id, ...args)`).
        if let (Value::Object(fo), Value::Object(ao)) = (&callee, &arr) {
            if matches!(&rt.heap.get(*fo).kind, Kind::Native(nat) if nat.special == 0) {
                let dense_ok = matches!(
                    &rt.heap.get(*ao).kind,
                    Kind::Array(a) if a.sparse == 0 && a.elems.len() == a.len as usize && a.elems.len() <= 16
                );
                if dense_ok && rt.heap.get(*ao).proto == Some(rt.intr.array_proto) {
                    let mut buf: [Value; 16] = std::array::from_fn(|_| Value::Undefined);
                    let len = match &rt.heap.get(*ao).kind {
                        Kind::Array(a) => {
                            for (i, slot) in a.elems.iter().enumerate() {
                                buf[i] = slot.clone().unwrap_or(Value::Undefined);
                            }
                            a.elems.len()
                        }
                        _ => unreachable!(),
                    };
                    let v = rt.call_native(*fo, &this, &buf[..len], Value::Undefined)?;
                    rt.heap.val_stack.fpush(v);
                    return Ok(());
                }
            }
        }
        let args = rt.list_from_array_like(&arr)?;
        if !rt.is_callable(&callee) {
            return Err(rt.call_site_not_callable(&callee));
        }
        let base = rt.frames.len();
        let v = match rt.enter_call(callee, this, args)? {
            Some(v) => v,
            None => rt.run(base)?,
        };
        rt.heap.val_stack.fpush(v);
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::IterNext(target)`: returns `0` (pushed next value), `2` (done -> jump), or `1` (throw).
pub unsafe extern "C" fn jit_iter_next(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    // Zero-sync ultra-fast path for dense-array iteration (never allocates or triggers GC).
    if c.val_len > c.stack_base && c.val_len < c.val_cap {
        let top = unsafe { &*c.val_ptr.add(c.val_len - 1) };
        if let Value::Object(rec) = *top {
            let rt = unsafe { &mut *c.rt };
            if let Kind::IterRecord(ir) = &mut rt.heap.get_mut(rec).kind {
                if ir.done {
                    return 2;
                }
                if let Some((arr, i)) = ir.array {
                    let hit = match &rt.heap.get(arr).kind {
                        Kind::Array(a) => {
                            if i < a.len {
                                match a.elems.get(i as usize) {
                                    Some(Some(v)) => Some(Some(v.clone())),
                                    _ => None, // sparse hole -> fall through to slow path
                                }
                            } else {
                                Some(None) // done
                            }
                        }
                        _ => Some(None),
                    };
                    match hit {
                        Some(Some(v)) => {
                            if let Kind::IterRecord(ir) = &mut rt.heap.get_mut(rec).kind {
                                ir.array = Some((arr, i + 1));
                            }
                            unsafe {
                                c.val_ptr.add(c.val_len).write(v);
                            }
                            c.val_len += 1;
                            return 0;
                        }
                        Some(None) => {
                            if let Kind::IterRecord(ir) = &mut rt.heap.get_mut(rec).kind {
                                ir.array = Some((arr, i + 1));
                                ir.done = true;
                            }
                            return 2;
                        }
                        None => {} // fall through to slow path for sparse hole
                    }
                } else if let (Value::Object(io), Value::Object(no)) = (&ir.iter, &ir.next) {
                    let (io, no) = (*io, *no);
                    if no == rt.intr.set_iter_next || no == rt.intr.map_iter_next {
                        let coll_step = match &rt.heap.get(io).kind {
                            Kind::Iter(st) => match &**st {
                                crate::heap::IterState::Set { obj, cursor, kind: crate::heap::IterKind::Values | crate::heap::IterKind::Keys, done: false } => Some((*obj, *cursor, 0u8)),
                                crate::heap::IterState::Map { obj, cursor, kind: crate::heap::IterKind::Keys, done: false } => Some((*obj, *cursor, 1u8)),
                                crate::heap::IterState::Map { obj, cursor, kind: crate::heap::IterKind::Values, done: false } => Some((*obj, *cursor, 2u8)),
                                _ => None,
                            },
                            _ => None,
                        };
                        if let Some((coll, cursor, mode)) = coll_step {
                            let val = match &mut rt.heap.get_mut(coll).kind {
                                Kind::Set(m) if mode == 0 => {
                                    let k = m.next_key(cursor);
                                    if k.is_none() { m.close_cursor(cursor); }
                                    k
                                }
                                Kind::Map(m) if mode == 1 => {
                                    let k = m.next_key(cursor);
                                    if k.is_none() { m.close_cursor(cursor); }
                                    k
                                }
                                Kind::Map(m) if mode == 2 => {
                                    let v = m.next_value(cursor);
                                    if v.is_none() { m.close_cursor(cursor); }
                                    v
                                }
                                _ => None,
                            };
                            match val {
                                Some(v) => {
                                    unsafe {
                                        c.val_ptr.add(c.val_len).write(v);
                                    }
                                    c.val_len += 1;
                                    return 0;
                                }
                                None => {
                                    if let Kind::Iter(st) = &mut rt.heap.get_mut(io).kind {
                                        if let crate::heap::IterState::Map { done, .. } | crate::heap::IterState::Set { done, .. } = &mut **st {
                                            *done = true;
                                        }
                                    }
                                    if let Kind::IterRecord(ir) = &mut rt.heap.get_mut(rec).kind {
                                        ir.done = true;
                                    }
                                    return 2;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let rt = unsafe { c.sync_to_rt() };
    let stack_base = rt.frames.last().map(|f| f.stack_base as usize).unwrap_or(0);
    let slen = rt.heap.val_stack.len();
    if slen <= stack_base {
        return 2;
    }
    let Value::Object(rec) = rt.heap.val_stack[slen - 1] else {
        return 2;
    };
    // Ultra-fast dense-array iterator step (zero extra allocation, stays in JIT).
    if let Kind::IterRecord(ir) = &mut rt.heap.get_mut(rec).kind {
        if ir.done {
            return 2;
        }
        if let Some((arr, i)) = ir.array {
            ir.array = Some((arr, i + 1));
            let res = match &rt.heap.get(arr).kind {
                Kind::Array(a) => {
                    if i < a.len {
                        match a.elems.get(i as usize) {
                            Some(Some(v)) => Some(Ok(v.clone())),
                            _ => Some(Err(())),
                        }
                    } else {
                        None
                    }
                }
                _ => None,
            };
            match res {
                Some(Ok(v)) => {
                    rt.heap.val_stack.fpush(v);
                    unsafe { c.refresh_from_rt() };
                    return 0;
                }
                None => {
                    if let Kind::IterRecord(ir) = &mut rt.heap.get_mut(rec).kind {
                        ir.done = true;
                    }
                    return 2;
                }
                Some(Err(())) => {
                    // Sparse array hole: fall back to full `get_o`.
                    if let Some(f) = rt.frames.last_mut() {
                        f.pc = pc + 1;
                    }
                    return match rt.get_o(arr, crate::value::PropKey::Index(i)) {
                        Ok(v) => {
                            rt.heap.val_stack.fpush(v);
                            unsafe { c.refresh_from_rt() };
                            0
                        }
                        Err(e) => {
                            unsafe { c.refresh_from_rt() };
                            c.exit_kind = EXIT_THROW;
                            c.thrown = Some(e);
                            1
                        }
                    };
                }
            }
        }
    }
    // Fast direct stepping for built-in RegExp (`matchAll`) and Map/Set iterators
    // (avoids allocating `{ value, done }` wrapper objects and `call_value` overhead).
    let builtin_iter = match &rt.heap.get(rec).kind {
        Kind::IterRecord(ir) if !ir.done && ir.array.is_none() => match (&ir.iter, &ir.next) {
            (Value::Object(io), Value::Object(no)) => {
                let is_builtin = matches!(
                    &rt.heap.get(*no).kind,
                    Kind::Native(nat) if nat.special == 0 && matches!(nat.f, crate::heap::NativeFn::Ptr(p) if p as usize == crate::builtins::iter::builtin_next as *const () as usize)
                );
                if is_builtin { Some(*io) } else { None }
            }
            _ => None,
        },
        _ => None,
    };
    if let Some(io) = builtin_iter {
        match &rt.heap.get(io).kind {
            Kind::Iter(st) if matches!(**st, crate::heap::IterState::RegExp { .. }) => {
                if let Some(f) = rt.frames.last_mut() {
                    f.pc = pc + 1;
                }
                match rt.regexp_iter_fast_step(io) {
                    Ok(Some(Some(v))) => {
                        rt.heap.val_stack.fpush(v);
                        unsafe { c.refresh_from_rt() };
                        return 0;
                    }
                    Ok(Some(None)) => {
                        if let Kind::IterRecord(ir) = &mut rt.heap.get_mut(rec).kind {
                            ir.done = true;
                        }
                        unsafe { c.refresh_from_rt() };
                        return 2;
                    }
                    Ok(None) => {} // fall through to general `iter_step`
                    Err(e) => {
                        if let Kind::IterRecord(ir) = &mut rt.heap.get_mut(rec).kind {
                            ir.done = true;
                        }
                        unsafe { c.refresh_from_rt() };
                        c.exit_kind = EXIT_THROW;
                        c.thrown = Some(e);
                        return 1;
                    }
                }
            }
            Kind::Iter(st) => {
                let map_set_info = match &**st {
                    crate::heap::IterState::Map { obj, cursor, kind, done: false } => Some((*obj, *cursor, *kind, false)),
                    crate::heap::IterState::Set { obj, cursor, kind, done: false } => Some((*obj, *cursor, *kind, true)),
                    crate::heap::IterState::Map { done: true, .. } | crate::heap::IterState::Set { done: true, .. } => {
                        if let Kind::IterRecord(ir) = &mut rt.heap.get_mut(rec).kind {
                            ir.done = true;
                        }
                        return 2;
                    }
                    _ => None,
                };
                if let Some((coll, cursor, kind, is_set)) = map_set_info {
                    let out = match &mut rt.heap.get_mut(coll).kind {
                        Kind::Map(m) | Kind::Set(m) => {
                            let res = match kind {
                                crate::heap::IterKind::Keys => m.next_key(cursor).map(|k| (k, None)),
                                crate::heap::IterKind::Values => {
                                    if is_set { m.next_key(cursor).map(|k| (k, None)) } else { m.next_value(cursor).map(|v| (v, None)) }
                                }
                                crate::heap::IterKind::Entries => {
                                    if is_set {
                                        m.next_key(cursor).map(|k| { let k2 = k.clone(); (k, Some(k2)) })
                                    } else {
                                        m.next_entry(cursor).map(|(k, v)| (k, Some(v)))
                                    }
                                }
                            };
                            if res.is_none() {
                                m.close_cursor(cursor);
                            }
                            res
                        }
                        _ => None,
                    };
                    match out {
                        Some((a, None)) => {
                            rt.heap.val_stack.fpush(a);
                            unsafe { c.refresh_from_rt() };
                            return 0;
                        }
                        Some((k, Some(v))) => {
                            let pair = Value::Object(rt.new_array_from(vec![k, v]));
                            rt.heap.val_stack.fpush(pair);
                            unsafe { c.refresh_from_rt() };
                            return 0;
                        }
                        None => {
                            if let Kind::Iter(st) = &mut rt.heap.get_mut(io).kind {
                                if let crate::heap::IterState::Map { done, .. } | crate::heap::IterState::Set { done, .. } = &mut **st {
                                    *done = true;
                                }
                            }
                            if let Kind::IterRecord(ir) = &mut rt.heap.get_mut(rec).kind {
                                ir.done = true;
                            }
                            unsafe { c.refresh_from_rt() };
                            return 2;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    match rt.iter_step(rec) {
        Ok(Some(v)) => {
            rt.heap.val_stack.fpush(v);
            unsafe { c.refresh_from_rt() };
            0
        }
        Ok(None) => {
            unsafe { c.refresh_from_rt() };
            2
        }
        Err(e) => {
            unsafe { c.refresh_from_rt() };
            c.exit_kind = EXIT_THROW;
            c.thrown = Some(e);
            1
        }
    }
}

/// Scalar-replacement fast path for non-escaping `for (const m of text.matchAll(re)) acc += m[k].length;`.
/// Returns `2` when the entire iterator was consumed (caller jumps to `done_target`),
/// `0` when the fast path doesn't apply or bails out mid-loop (caller falls back to normal `IterNext`),
/// or `1` when a `RangeError` (regex step limit) was thrown.
pub unsafe extern "C" fn jit_matchall_sum_cap_len(ctx: *mut JitCtx, pc: usize, packed: u64) -> u32 {
    let c = unsafe { &mut *ctx };
    let acc_reg = (packed & 0xFFFF) as usize;
    let cap_idx = ((packed >> 16) & 0xFFFF) as usize;
    if c.has_steps != 0 || c.val_len <= c.stack_base {
        return 0;
    }
    let rt = unsafe { &mut *c.rt };
    if rt.terminated || rt.deadline.is_some() {
        return 0;
    }
    // Verify `acc_reg` currently holds a finite/numeric `Value::Number`.
    let acc_ptr = unsafe { c.regs_ptr.add(acc_reg) };
    let mut acc = match unsafe { &*acc_ptr } {
        Some(Value::Number(n)) => *n,
        _ => return 0,
    };
    let Value::Object(rec) = (unsafe { &*c.val_ptr.add(c.val_len - 1) }) else {
        return 0;
    };
    let rec = *rec;
    let io = match &rt.heap.get(rec).kind {
        Kind::IterRecord(ir) if !ir.done && ir.array.is_none() => match (&ir.iter, &ir.next) {
            (Value::Object(io), Value::Object(no)) => {
                let is_builtin = matches!(
                    &rt.heap.get(*no).kind,
                    Kind::Native(nat) if nat.special == 0 && matches!(nat.f, crate::heap::NativeFn::Ptr(p) if p as usize == crate::builtins::iter::builtin_next as *const () as usize)
                );
                if is_builtin { *io } else { return 0 }
            }
            _ => return 0,
        },
        _ => return 0,
    };
    let (ro, s, global, unicode) = match &rt.heap.get(io).kind {
        Kind::Iter(st) => match &**st {
            crate::heap::IterState::RegExp { re: Value::Object(ro), s, global: true, unicode, done: false } => {
                (*ro, s.clone(), true, *unicode)
            }
            _ => return 0,
        },
        _ => return 0,
    };
    let _ = global;
    // Verify plain RegExp with built-in `exec` and writable numeric `lastIndex`.
    let rp = rt.intr.regexp_proto;
    let rp_obj = rt.heap.get(rp);
    if rp_obj.has_host_hooks
        || !matches!(
            rp_obj.props.get(crate::value::PropKey::Atom(crate::interner::atoms::EXEC)),
            Some(crate::heap::Prop { slot: crate::heap::Slot::Data(Value::Object(eo)), .. }) if *eo == rt.intr.regexp_exec
        )
    {
        return 0;
    }
    let (re_ptr, f, mut pos, fast_li_slot0) = {
        let ro_obj = rt.heap.get(ro);
        if ro_obj.proto != Some(rp) || ro_obj.has_host_hooks {
            return 0;
        }
        let Kind::RegExp(d) = &ro_obj.kind else { return 0 };
        if !d.f.global || d.f.sticky || d.re.ngroups() + 1 > 16 || cap_idx > d.re.ngroups() {
            return 0;
        }
        let (li_prop, slot0) = if let Some((sh, vals)) = ro_obj.props.shaped_vals() {
            if sh.len() == 1 && sh.keys()[0] == crate::value::PropKey::Atom(crate::interner::atoms::LAST_INDEX) {
                (vals.first(), true)
            } else {
                if ro_obj.props.contains(crate::value::PropKey::Atom(crate::interner::atoms::EXEC)) {
                    return 0;
                }
                (ro_obj.props.get(crate::value::PropKey::Atom(crate::interner::atoms::LAST_INDEX)), false)
            }
        } else {
            if ro_obj.props.contains(crate::value::PropKey::Atom(crate::interner::atoms::EXEC)) {
                return 0;
            }
            (ro_obj.props.get(crate::value::PropKey::Atom(crate::interner::atoms::LAST_INDEX)), false)
        };
        let li = match li_prop {
            Some(crate::heap::Prop { slot: crate::heap::Slot::Data(Value::Number(n)), flags })
                if (*flags & crate::heap::W) != 0 && *n >= 0.0 && *n <= (u32::MAX as f64) && n.fract() == 0.0 =>
            {
                *n as usize
            }
            _ => return 0,
        };
        (std::rc::Rc::as_ptr(&d.re), d.f, li, slot0)
    };
    let _ = f;
    let re: &crate::regex::Regex = unsafe { &*re_ptr };
    let input = s.as_slice();
    let n_caps = re.ngroups() + 1;
    let mut caps = [None; 16];
    let mut last_caps = [None; 10];
    let mut matched_any = false;

    let set_last_index = |rt: &mut crate::interp::Runtime, v: usize| {
        let slot_opt = if fast_li_slot0 {
            rt.heap.get_mut(ro).props.shaped_slot_mut(0)
        } else {
            rt.heap.get_mut(ro).props.get_mut(crate::value::PropKey::Atom(crate::interner::atoms::LAST_INDEX))
        };
        if let Some(crate::heap::Prop { slot: crate::heap::Slot::Data(slot), .. }) = slot_opt {
            *slot = Value::Number(v as f64);
        }
    };

    while pos <= input.len() {
        match re.find_from_into(input, pos, &mut caps[..n_caps]) {
            Err(crate::regex::MatchError::StepLimit) => {
                // Commit progress up to here and throw the exact RangeError.
                unsafe {
                    *acc_ptr = Some(Value::Number(acc));
                }
                if matched_any {
                    rt.last_match = Some((s, last_caps, n_caps));
                }
                set_last_index(rt, pos);
                let rt = unsafe { c.sync_to_rt() };
                if let Some(fr) = rt.frames.last_mut() {
                    fr.pc = pc + 1;
                }
                let err = rt.range_error("Regular expression too complex (backtracking limit exceeded)");
                unsafe { c.refresh_from_rt() };
                c.exit_kind = EXIT_THROW;
                c.thrown = Some(err);
                return 1;
            }
            Ok(false) => break,
            Ok(true) => {
                let Some((ca, cb)) = caps[cap_idx] else {
                    // Unmatched capture (`undefined.length` must throw `TypeError`):
                    // commit accumulated `acc`, `lastIndex` = `pos` (before this match), and fall back to normal loop!
                    unsafe {
                        *acc_ptr = Some(Value::Number(acc));
                    }
                    if matched_any {
                        rt.last_match = Some((s, last_caps, n_caps));
                    }
                    set_last_index(rt, pos);
                    return 0;
                };
                acc += (cb - ca) as f64;
                let (ms, me) = caps[0].unwrap_or((pos, pos));
                caps[0] = Some((ms, me));
                for (dst, src) in last_caps.iter_mut().zip(&caps[..n_caps]) {
                    *dst = *src;
                }
                matched_any = true;
                pos = if ms == me { crate::builtins::regexp::advance_index(&s, me, unicode) } else { me };
            }
        }
    }
    unsafe {
        *acc_ptr = Some(Value::Number(acc));
    }
    if matched_any {
        rt.last_match = Some((s, last_caps, n_caps));
    }
    set_last_index(rt, 0);
    if let Kind::Iter(st) = &mut rt.heap.get_mut(io).kind {
        if let crate::heap::IterState::RegExp { done, .. } = &mut **st {
            *done = true;
        }
    }
    if let Kind::IterRecord(ir) = &mut rt.heap.get_mut(rec).kind {
        ir.done = true;
    }
    2
}

/// Helper for `Op::Closure(idx)`.
pub unsafe extern "C" fn jit_closure(ctx: *mut JitCtx, idx: u32) {
    let c = unsafe { &mut *ctx };
    // Zero-sync fast path when val_stack has spare capacity and closure is a non-generator arrow/plain fn.
    if c.val_len < c.val_cap {
        let rt = unsafe { &mut *c.rt };
        let (proto_opt, env) = {
            let f = rt.frames.last().unwrap();
            (f.code.funcs.get(idx as usize).cloned(), f.env)
        };
        if let Some(proto) = proto_opt {
            if !proto.is_generator {
                let o = rt.make_closure_unrooted(proto, env);
                unsafe {
                    c.val_ptr.add(c.val_len).write(Value::Object(o));
                }
                c.val_len += 1;
                c.objs_ptr = rt.heap.objects.as_mut_ptr();
                c.objs_len = rt.heap.objects.len();
                return;
            }
            let rt = unsafe { c.sync_to_rt() };
            let o = rt.make_closure_unrooted(proto, env);
            rt.heap.val_stack.fpush(Value::Object(o));
            unsafe { c.refresh_from_rt() };
            return;
        }
    }
    let rt = unsafe { c.sync_to_rt() };
    let (proto, env) = {
        let f = rt.frames.last().unwrap();
        (f.code.funcs.get(idx as usize).cloned(), f.env)
    };
    if let Some(proto) = proto {
        let o = rt.make_closure_unrooted(proto, env);
        rt.heap.val_stack.fpush(Value::Object(o));
    } else {
        rt.heap.val_stack.fpush(Value::Undefined);
    }
    unsafe { c.refresh_from_rt() };
}

/// Helper for `Op::ClosureCap { func, reg }`: `packed = (func << 16) | reg`.
pub unsafe extern "C" fn jit_closure_cap(ctx: *mut JitCtx, packed: u64) {
    let c = unsafe { &mut *ctx };
    let idx = (packed >> 16) as usize;
    let reg = (packed & 0xFFFF) as usize;
    let cap = unsafe { (*c.regs_ptr.add(reg)).clone() };
    if c.val_len < c.val_cap {
        let rt = unsafe { &mut *c.rt };
        let (proto_opt, env) = {
            let f = rt.frames.last().unwrap();
            (f.code.funcs.get(idx).cloned(), f.env)
        };
        if let Some(proto) = proto_opt {
            if !proto.is_generator {
                let o = rt.make_closure_cap_unrooted(proto, env, cap);
                unsafe {
                    c.val_ptr.add(c.val_len).write(Value::Object(o));
                }
                c.val_len += 1;
                c.objs_ptr = rt.heap.objects.as_mut_ptr();
                c.objs_len = rt.heap.objects.len();
                return;
            }
            let rt = unsafe { c.sync_to_rt() };
            let o = rt.make_closure_cap_unrooted(proto, env, cap);
            rt.heap.val_stack.fpush(Value::Object(o));
            unsafe { c.refresh_from_rt() };
            return;
        }
    }
    let rt = unsafe { c.sync_to_rt() };
    let (proto, env) = {
        let f = rt.frames.last().unwrap();
        (f.code.funcs.get(idx).cloned(), f.env)
    };
    if let Some(proto) = proto {
        let o = rt.make_closure_cap_unrooted(proto, env, cap);
        rt.heap.val_stack.fpush(Value::Object(o));
    } else {
        rt.heap.val_stack.fpush(Value::Undefined);
    }
    unsafe { c.refresh_from_rt() };
}

/// Helper for `Op::GetCaptured(name)`.
pub unsafe extern "C" fn jit_get_captured(ctx: *mut JitCtx, pc: usize, name: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { &mut *c.rt };
    let fo = rt.frames.last().and_then(|f| f.func);
    let val = fo.and_then(|id| match &rt.heap.get(id).kind {
        Kind::Closure(cl) => cl.captured.clone(),
        _ => None,
    });
    if let Some(v) = val {
        if c.val_len < c.val_cap {
            unsafe {
                c.val_ptr.add(c.val_len).write(v);
            }
            c.val_len += 1;
            return 0;
        }
        let rt = unsafe { c.sync_to_rt() };
        rt.heap.val_stack.fpush(v);
        unsafe { c.refresh_from_rt() };
        return 0;
    }
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let err = rt.jit_throw_tdz_inner(name);
    unsafe { c.refresh_from_rt() };
    c.exit_kind = EXIT_THROW;
    c.thrown = Some(err);
    1
}

/// Direct Tier-2A leaf helper for `map.set(prefix_const + u32_key, num_val)` — zero `JsStr` alloc on update.
pub unsafe extern "C" fn jit_map_set_prefix_u32(
    ctx: *mut JitCtx,
    map_ptr: *mut crate::heap::MapData,
    prefix_and_key: u64,
    val_bits: u64,
) {
    let c = unsafe { &mut *ctx };
    let const_idx = (prefix_and_key >> 32) as usize;
    let key_u32 = prefix_and_key as u32;
    let val = Value::Number(f64::from_bits(val_bits));
    if let Value::String(prefix) = unsafe { &*c.consts_ptr.add(const_idx) } {
        let inserted = unsafe { (*map_ptr).set_prefix_u32(prefix.as_slice(), key_u32, val) };
        if inserted {
            let rt = unsafe { &mut *c.rt };
            rt.heap.bytes += 48;
        }
    }
}

/// Direct Tier-2A leaf helper for `map.set(short_ascii_prefix + u32_key, num_val)` when
/// `plen in 1..=3` and `plen + dlen <= 7` (skips `consts_ptr`, `JsStr`, and `[u16; 24]` buffer).
pub unsafe extern "C" fn jit_map_set_short_prefix_u32(
    ctx: *mut JitCtx,
    map_ptr: *mut crate::heap::MapData,
    packed_prefix_and_key: u64,
    val_bits: u64,
) {
    let inserted = unsafe { (*map_ptr).set_short_prefix_u32(packed_prefix_and_key, Value::Number(f64::from_bits(val_bits))) };
    if inserted {
        let c = unsafe { &mut *ctx };
        let rt = unsafe { &mut *c.rt };
        rt.heap.bytes += 48;
    }
}

/// Direct Tier-2A leaf helper for `map.get(short_ascii_prefix + u32_key)` — no `ctx` or `JsStr` needed.
pub unsafe extern "C" fn jit_map_get_short_prefix_u32(
    map_ptr: *const crate::heap::MapData,
    packed_prefix_and_key: u64,
    out_num: *mut f64,
) -> u32 {
    if let Some(Value::Number(n)) = unsafe { (*map_ptr).get_short_prefix_u32(packed_prefix_and_key) } {
        unsafe { out_num.write(*n) };
        1
    } else {
        0
    }
}

/// Direct Tier-2A leaf helper for `map.has(short_ascii_prefix + u32_key)` / `set.has(...)`.
pub unsafe extern "C" fn jit_map_has_short_prefix_u32(
    map_ptr: *const crate::heap::MapData,
    packed_prefix_and_key: u64,
) -> u32 {
    u32::from(unsafe { (*map_ptr).has_short_prefix_u32(packed_prefix_and_key) })
}

/// Direct Tier-2A leaf helper for `map.delete(short_ascii_prefix + u32_key)` / `set.delete(...)`.
pub unsafe extern "C" fn jit_map_delete_short_prefix_u32(
    map_ptr: *mut crate::heap::MapData,
    packed_prefix_and_key: u64,
) -> u32 {
    u32::from(unsafe { (*map_ptr).delete_short_prefix_u32(packed_prefix_and_key) })
}

/// Direct Tier-2A leaf helper for `set.add(short_ascii_prefix + u32_key)`.
pub unsafe extern "C" fn jit_set_add_short_prefix_u32(
    ctx: *mut JitCtx,
    set_ptr: *mut crate::heap::MapData,
    packed_prefix_and_key: u64,
) {
    let inserted = unsafe { (*set_ptr).add_if_absent_short_prefix_u32(packed_prefix_and_key) };
    if inserted {
        let c = unsafe { &mut *ctx };
        let rt = unsafe { &mut *c.rt };
        rt.heap.bytes += 48;
    }
}

/// Direct Tier-2A leaf helper for `s += prefix_const + u32_key` — appends directly into `s`'s
/// uniquely-owned `Flat::Buf` in place with zero temporary `JsStr` allocation.
/// Returns `0` on success, `1` on `max_str_len` overflow (triggering clean deopt at `Op::Add`).
pub unsafe extern "C" fn jit_str_append_prefix_u32(
    ctx: *mut JitCtx,
    s_slot: u32,
    prefix_and_key: u64,
) -> u32 {
    let c = unsafe { &*ctx };
    let const_idx = (prefix_and_key >> 32) as usize;
    let key_u32 = prefix_and_key as u32;
    let Value::String(prefix) = (unsafe { &*c.consts_ptr.add(const_idx) }) else {
        return 1;
    };
    let Some(Value::String(dst)) = (unsafe { &mut *c.regs_ptr.add(s_slot as usize) }) else {
        return 1;
    };
    let max_len = unsafe { (*c.rt).max_str_len };
    if dst.len().saturating_add(prefix.len()).saturating_add(10) > max_len {
        return 1;
    }
    dst.push_prefix_u32_in_place(prefix.as_slice(), key_u32);
    0
}

/// Direct Tier-2A leaf helper for `s += short_latin1_prefix (1..=3 bytes) + u32_key` —
/// skips `consts_ptr`, `prefix.as_slice()`, and `u32_dlen` on the hot uniquely-owned `Flat::Buf` path.
pub unsafe extern "C" fn jit_str_append_short_prefix_u32(
    ctx: *mut JitCtx,
    s_slot: u32,
    packed_prefix_and_key: u64,
) -> u32 {
    let c = unsafe { &*ctx };
    let Some(Value::String(dst)) = (unsafe { &mut *c.regs_ptr.add(s_slot as usize) }) else {
        return 1;
    };
    let plen = (packed_prefix_and_key >> 56) as usize;
    let max_len = unsafe { (*c.rt).max_str_len };
    if dst.len().saturating_add(plen + 10) > max_len {
        return 1;
    }
    dst.push_short_prefix_u32_in_place(packed_prefix_and_key);
    0
}

/// Stack-resident cursor for Tier-2A inline `s += short_prefix + u32` loops.
#[repr(C)]
pub struct StrAppendCursor {
    pub ptr: *mut u16,
    pub len: usize,
    pub cap_limit: usize,
}

/// 2 UTF-16 decimal digits packed in a `u32` (little-endian: low u16 = tens, high u16 = ones).
pub static DEC2_U16_PACKED: [u32; 100] = {
    let mut t = [0u32; 100];
    let mut i = 0usize;
    while i < 100 {
        let tens = (b'0' as u32) + ((i / 10) as u32);
        let ones = (b'0' as u32) + ((i % 10) as u32);
        t[i] = tens | (ones << 16);
        i += 1;
    }
    t
};

/// Pre-header helper for Tier-2A inline `s += prefix + u32`: ensures `regs[s_slot]` is a
/// uniquely-owned `Flat::Buf` and initializes `cur`. Returns `1` on success, `0` if not a string.
pub unsafe extern "C" fn jit_str_append_begin(
    ctx: *mut JitCtx,
    s_slot: u32,
    cur: *mut StrAppendCursor,
) -> u32 {
    let c = unsafe { &*ctx };
    let Some(Value::String(dst)) = (unsafe { &mut *c.regs_ptr.add(s_slot as usize) }) else {
        return 0;
    };
    let (ptr, len, cap) = dst.ensure_unique_flat_buf();
    let max_len = unsafe { (*c.rt).max_str_len };
    unsafe {
        (*cur).ptr = ptr;
        (*cur).len = len;
        (*cur).cap_limit = cap.min(max_len);
    }
    1
}

/// Commits the in-place appended length of `regs[s_slot]` on Tier-2A loop exit / safepoint / deopt.
pub unsafe extern "C" fn jit_str_append_commit(ctx: *mut JitCtx, s_slot: u32, len: usize) {
    let c = unsafe { &*ctx };
    if let Some(Value::String(dst)) = unsafe { &mut *c.regs_ptr.add(s_slot as usize) } {
        unsafe { dst.commit_flat_buf_len(len) };
    }
}

/// Cold grow/fallback helper for Tier-2A inline `s += short_prefix + u32`.
/// Returns `0` on success (with `*cur` refreshed), `1` on `max_str_len` overflow (triggering deopt).
pub unsafe extern "C" fn jit_str_append_grow_short(
    ctx: *mut JitCtx,
    s_slot: u32,
    cur: *mut StrAppendCursor,
    packed_prefix_and_key: u64,
) -> u32 {
    let c = unsafe { &*ctx };
    let Some(Value::String(dst)) = (unsafe { &mut *c.regs_ptr.add(s_slot as usize) }) else {
        return 1;
    };
    unsafe { dst.commit_flat_buf_len((*cur).len) };
    let plen = (packed_prefix_and_key >> 56) as usize;
    let max_len = unsafe { (*c.rt).max_str_len };
    if dst.len().saturating_add(plen + 10) > max_len {
        return 1;
    }
    dst.push_short_prefix_u32_in_place(packed_prefix_and_key);
    let (ptr, len, cap) = dst.ensure_unique_flat_buf();
    unsafe {
        (*cur).ptr = ptr;
        (*cur).len = len;
        (*cur).cap_limit = cap.min(max_len);
    }
    0
}

/// Cold grow/fallback helper for Tier-2A inline `s += const_prefix + u32`.
/// Returns `0` on success (with `*cur` refreshed), `1` on `max_str_len` overflow (triggering deopt).
pub unsafe extern "C" fn jit_str_append_grow_const(
    ctx: *mut JitCtx,
    s_slot: u32,
    cur: *mut StrAppendCursor,
    prefix_and_key: u64,
) -> u32 {
    let c = unsafe { &*ctx };
    let const_idx = (prefix_and_key >> 32) as usize;
    let key_u32 = prefix_and_key as u32;
    let Value::String(prefix) = (unsafe { &*c.consts_ptr.add(const_idx) }) else {
        return 1;
    };
    let Some(Value::String(dst)) = (unsafe { &mut *c.regs_ptr.add(s_slot as usize) }) else {
        return 1;
    };
    unsafe { dst.commit_flat_buf_len((*cur).len) };
    let max_len = unsafe { (*c.rt).max_str_len };
    if dst.len().saturating_add(prefix.len()).saturating_add(10) > max_len {
        return 1;
    }
    dst.push_prefix_u32_in_place(prefix.as_slice(), key_u32);
    let (ptr, len, cap) = dst.ensure_unique_flat_buf();
    unsafe {
        (*cur).ptr = ptr;
        (*cur).len = len;
        (*cur).cap_limit = cap.min(max_len);
    }
    0
}

/// Parallel flat cache for pre-verified `HoistKind::DenseArrayOfObjs` loops:
/// `vals` holds 8-byte `*mut Prop` pointers (1-instruction `mov dst, [base + idx*8]` in the hot loop),
/// while `ids` holds the matching `ObjId`s for cold exit/deopt recovery via `jit_dense_obj_id_for_vals`.
struct DenseObjCache {
    vals: Vec<*mut crate::heap::Prop>,
    ids: Vec<u32>,
}

thread_local! {
    static DENSE_OBJ_CACHE: std::cell::UnsafeCell<DenseObjCache> =
        const { std::cell::UnsafeCell::new(DenseObjCache { vals: Vec::new(), ids: Vec::new() }) };
}

/// Pre-header verifier for `HoistKind::DenseArrayOfObjs` in side-effect-free Tier-2A loops:
/// returns a non-null pointer to `DENSE_OBJ_CACHE.vals` (8-byte `*mut Prop` entries) iff
/// `arr.elems.len() <= 4096` and every element is a plain `Kind::Ordinary` object with
/// `!has_host_hooks`, exact `elem_shape`, `all_writable_data()`, and `Slot::Data(Value::Number(_))`
/// at every slot bit set in `num_slot_mask`. Returns null on any mismatch.
pub unsafe extern "C" fn jit_verify_dense_obj_array(
    ctx: *mut JitCtx,
    arr_reg_slot: u32,
    elem_shape: usize,
    num_slot_mask: u64,
) -> *const *mut crate::heap::Prop {
    let c = unsafe { &*ctx };
    let Some(Value::Object(arr_id)) = (unsafe { &*c.regs_ptr.add(arr_reg_slot as usize) }) else {
        return std::ptr::null();
    };
    let objs = unsafe { std::slice::from_raw_parts(c.objs_ptr, c.objs_len) };
    let Some(arr_obj) = objs.get(arr_id.0 as usize) else {
        return std::ptr::null();
    };
    let Kind::Array(ad) = &arr_obj.kind else {
        return std::ptr::null();
    };
    if ad.sparse != 0 || ad.elems.len() != ad.len as usize || ad.elems.len() > 4096 {
        return std::ptr::null();
    }
    if ad.elems.is_empty() {
        return std::ptr::NonNull::<*mut crate::heap::Prop>::dangling().as_ptr();
    }
    DENSE_OBJ_CACHE.with(|cell| {
        // SAFETY: thread-local leaf helper; no JS code or re-entrant Tier-2 loop can run here.
        let cache = unsafe { &mut *cell.get() };
        cache.vals.clear();
        cache.ids.clear();
        let need = ad.elems.len();
        if cache.vals.capacity() < need {
            cache.vals.reserve(need - cache.vals.capacity());
        }
        if cache.ids.capacity() < need {
            cache.ids.reserve(need - cache.ids.capacity());
        }
        for elem in &ad.elems {
            let Some(Value::Object(id)) = elem else {
                return std::ptr::null();
            };
            let Some(obj) = objs.get(id.0 as usize) else {
                return std::ptr::null();
            };
            if obj.has_host_hooks || !matches!(obj.kind, Kind::Ordinary) {
                return std::ptr::null();
            }
            let Some((sh, vals)) = obj.props.shaped_vals() else {
                return std::ptr::null();
            };
            if std::rc::Rc::as_ptr(sh) as usize != elem_shape || !sh.all_writable_data() {
                return std::ptr::null();
            }
            let mut mask = num_slot_mask;
            while mask != 0 {
                let slot = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                match vals.get(slot) {
                    Some(crate::heap::Prop { slot: crate::heap::Slot::Data(Value::Number(_)), .. }) => {}
                    _ => return std::ptr::null(),
                }
            }
            cache.vals.push(vals.as_ptr() as *mut crate::heap::Prop);
            cache.ids.push(id.0);
        }
        cache.vals.as_ptr()
    })
}

/// Cold exit/deopt helper: recovers the `ObjId` matching a pre-verified `vals_ptr` from `DENSE_OBJ_CACHE`.
pub unsafe extern "C" fn jit_dense_obj_id_for_vals(vals_ptr: *const crate::heap::Prop) -> u32 {
    DENSE_OBJ_CACHE.with(|cell| {
        // SAFETY: thread-local leaf helper; no JS code can run here.
        let cache = unsafe { &*cell.get() };
        let target = vals_ptr as *mut crate::heap::Prop;
        for (i, &p) in cache.vals.iter().enumerate() {
            if p == target {
                return cache.ids[i];
            }
        }
        0
    })
}

/// Swaps `elems` onto a recycled large backing buffer from the thread-local pool when `elems`
/// has already grown past 64 elements and a larger recycled buffer is available, avoiding OS
/// `mmap`/page-faults and intermediate doubling copies.
#[inline]
unsafe fn try_swap_large_array_elems(_ctx: *mut JitCtx, elems: &mut Vec<Option<Value>>) -> bool {
    let old_cap = elems.capacity();
    if old_cap < 64 {
        return false;
    }
    if let Some(mut big) = crate::heap::take_large_array_elems(old_cap) {
        let len = elems.len();
        // SAFETY: `big` is empty with `big.capacity() > old_cap >= len`; bitwise move preserves ownership.
        unsafe {
            std::ptr::copy_nonoverlapping(elems.as_ptr(), big.as_mut_ptr(), len);
            big.set_len(len);
            elems.set_len(0);
        }
        let old = std::mem::replace(elems, big);
        crate::heap::recycle_large_array_elems(old);
        return true;
    }
    false
}

/// Cold reallocation helper for Tier-2A `arr.push(num)` when `elems.len() == elems.capacity()`.
/// Returns the new array length (`>= 1`), or `0` on guard failure / length overflow (triggering clean deopt).
pub unsafe extern "C" fn jit_array_push_num_grow(
    ctx: *mut JitCtx,
    obj_ptr: *mut crate::heap::Object,
    val_bits: u64,
) -> u32 {
    let obj = unsafe { &mut *obj_ptr };
    let Kind::Array(ad) = &mut obj.kind else {
        return 0;
    };
    if ad.sparse != 0 || !ad.len_writable || ad.elems.len() != ad.len as usize || ad.len >= (u32::MAX / 2) {
        return 0;
    }
    let old_cap = ad.elems.capacity();
    if ad.elems.len() == old_cap {
        unsafe { try_swap_large_array_elems(ctx, &mut ad.elems) };
    }
    ad.elems.push(Some(Value::Number(f64::from_bits(val_bits))));
    ad.len += 1;
    let new_cap = ad.elems.capacity();
    if new_cap > old_cap {
        let c = unsafe { &mut *ctx };
        let rt = unsafe { &mut *c.rt };
        rt.heap.bytes += (new_cap - old_cap) * std::mem::size_of::<Option<Value>>();
    }
    ad.len
}

/// Direct Tier-2A leaf helper for `arr.push(prefix_const + u32_key)` on a guarded dense array.
/// Returns the new array length (`>= 1`), or `0` on length overflow (triggering clean deopt).
pub unsafe extern "C" fn jit_array_push_prefix_u32(
    ctx: *mut JitCtx,
    obj_ptr: *mut crate::heap::Object,
    prefix_and_key: u64,
) -> u32 {
    let c = unsafe { &mut *ctx };
    let const_idx = (prefix_and_key >> 32) as usize;
    let key_u32 = prefix_and_key as u32;
    let Value::String(prefix) = (unsafe { &*c.consts_ptr.add(const_idx) }) else {
        return 0;
    };
    let obj = unsafe { &mut *obj_ptr };
    let Kind::Array(ad) = &mut obj.kind else {
        return 0;
    };
    if ad.sparse != 0 || !ad.len_writable || ad.elems.len() != ad.len as usize || ad.len >= u32::MAX - 1 {
        return 0;
    }
    let s = JsStr::from_prefix_u32(prefix.as_slice(), key_u32);
    let old_cap = ad.elems.capacity();
    if ad.elems.len() == old_cap {
        unsafe { try_swap_large_array_elems(ctx, &mut ad.elems) };
    }
    ad.elems.push(Some(Value::String(s)));
    ad.len += 1;
    let new_cap = ad.elems.capacity();
    let new_len = ad.len;
    if new_cap > old_cap {
        let rt = unsafe { &mut *c.rt };
        rt.heap.bytes += (new_cap - old_cap) * std::mem::size_of::<Option<Value>>();
    }
    new_len
}

/// Returns the current thread's `STR_POOL` `Vec<Rc<StrInner>>` pointer for inline `JsStr` allocation in Tier-2A.
pub unsafe extern "C" fn jit_str_pool_ptr() -> *mut std::ffi::c_void {
    crate::value::str_pool_vec_ptr() as *mut std::ffi::c_void
}

/// Direct Tier-2A leaf helper for `arr.push(short_latin1_prefix (1..=3 bytes) + u32_key)` —
/// skips `consts_ptr` and `prefix.as_slice()`, writing directly into a recycled inline `StrInner`.
pub unsafe extern "C" fn jit_array_push_short_prefix_u32(
    ctx: *mut JitCtx,
    obj_ptr: *mut crate::heap::Object,
    packed_prefix_and_key: u64,
) -> u32 {
    let obj = unsafe { &mut *obj_ptr };
    let Kind::Array(ad) = &mut obj.kind else {
        return 0;
    };
    if ad.sparse != 0 || !ad.len_writable || ad.elems.len() != ad.len as usize || ad.len >= u32::MAX - 1 {
        return 0;
    }
    let s = JsStr::from_short_prefix_u32(packed_prefix_and_key);
    // Refill `STR_POOL` in batches when empty so subsequent iterations stay on the inline x64 path.
    crate::value::refill_inline_str_pool(128);
    let len = ad.elems.len();
    if len < ad.elems.capacity() {
        // SAFETY: `len < ad.elems.capacity()`.
        unsafe {
            ad.elems.as_mut_ptr().add(len).write(Some(Value::String(s)));
            ad.elems.set_len(len + 1);
        }
        let new_len = (len + 1) as u32;
        ad.len = new_len;
        return new_len;
    }
    let old_cap = ad.elems.capacity();
    unsafe { try_swap_large_array_elems(ctx, &mut ad.elems) };
    ad.elems.push(Some(Value::String(s)));
    ad.len += 1;
    let new_cap = ad.elems.capacity();
    let new_len = ad.len;
    if new_cap > old_cap {
        let c = unsafe { &mut *ctx };
        let rt = unsafe { &mut *c.rt };
        rt.heap.bytes += (new_cap - old_cap) * std::mem::size_of::<Option<Value>>();
    }
    new_len
}

/// Direct Tier-2A leaf helper for `map.set(num_key, num_val)`.
pub unsafe extern "C" fn jit_map_set_num(
    ctx: *mut JitCtx,
    map_ptr: *mut crate::heap::MapData,
    key_bits: u64,
    val_bits: u64,
) {
    let inserted = unsafe { (*map_ptr).set(Value::Number(f64::from_bits(key_bits)), Value::Number(f64::from_bits(val_bits))) };
    if inserted {
        let c = unsafe { &mut *ctx };
        let rt = unsafe { &mut *c.rt };
        rt.heap.bytes += 48;
    }
}

/// Direct Tier-2A leaf helper for `map.get(num_key)`. Returns `1` and writes `*out_num` if the entry
/// exists and is a `Value::Number`; returns `0` otherwise (triggering clean deopt).
pub unsafe extern "C" fn jit_map_get_num(
    map_ptr: *const crate::heap::MapData,
    key_bits: u64,
    out_num: *mut f64,
) -> u32 {
    if let Some(Value::Number(n)) = unsafe { (*map_ptr).get(&Value::Number(f64::from_bits(key_bits))) } {
        unsafe { out_num.write(*n) };
        1
    } else {
        0
    }
}

/// Direct Tier-2A leaf helper for `map.get(prefix_const + u32_key)` — zero `JsStr` alloc.
pub unsafe extern "C" fn jit_map_get_prefix_u32(
    ctx: *mut JitCtx,
    map_ptr: *const crate::heap::MapData,
    prefix_and_key: u64,
    out_num: *mut f64,
) -> u32 {
    let c = unsafe { &*ctx };
    let const_idx = (prefix_and_key >> 32) as usize;
    let key_u32 = prefix_and_key as u32;
    if let Value::String(prefix) = unsafe { &*c.consts_ptr.add(const_idx) } {
        if let Some(Value::Number(n)) = unsafe { (*map_ptr).get_prefix_u32(prefix.as_slice(), key_u32) } {
            unsafe { out_num.write(*n) };
            return 1;
        }
    }
    0
}

/// Direct Tier-2A leaf helper for `map.has(num_key)` / `set.has(num_key)`.
pub unsafe extern "C" fn jit_map_has_num(map_ptr: *const crate::heap::MapData, key_bits: u64) -> u32 {
    u32::from(unsafe { (*map_ptr).has(&Value::Number(f64::from_bits(key_bits))) })
}

/// Direct Tier-2A leaf helper for `map.has(prefix_const + u32_key)` / `set.has(prefix_const + u32_key)` — zero `JsStr` alloc.
pub unsafe extern "C" fn jit_map_has_prefix_u32(
    ctx: *mut JitCtx,
    map_ptr: *const crate::heap::MapData,
    prefix_and_key: u64,
) -> u32 {
    let c = unsafe { &*ctx };
    let const_idx = (prefix_and_key >> 32) as usize;
    let key_u32 = prefix_and_key as u32;
    if let Value::String(prefix) = unsafe { &*c.consts_ptr.add(const_idx) } {
        return u32::from(unsafe { (*map_ptr).has_prefix_u32(prefix.as_slice(), key_u32) });
    }
    0
}

/// Direct Tier-2A leaf helper for `map.delete(num_key)` / `set.delete(num_key)`.
pub unsafe extern "C" fn jit_map_delete_num(map_ptr: *mut crate::heap::MapData, key_bits: u64) -> u32 {
    u32::from(unsafe { (*map_ptr).delete(&Value::Number(f64::from_bits(key_bits))) })
}

/// Direct Tier-2A leaf helper for `map.delete(prefix_const + u32_key)` / `set.delete(prefix_const + u32_key)` — zero `JsStr` alloc.
pub unsafe extern "C" fn jit_map_delete_prefix_u32(
    ctx: *mut JitCtx,
    map_ptr: *mut crate::heap::MapData,
    prefix_and_key: u64,
) -> u32 {
    let c = unsafe { &*ctx };
    let const_idx = (prefix_and_key >> 32) as usize;
    let key_u32 = prefix_and_key as u32;
    if let Value::String(prefix) = unsafe { &*c.consts_ptr.add(const_idx) } {
        return u32::from(unsafe { (*map_ptr).delete_prefix_u32(prefix.as_slice(), key_u32) });
    }
    0
}

/// Direct Tier-2A leaf helper for `set.add(num_key)`.
pub unsafe extern "C" fn jit_set_add_num(ctx: *mut JitCtx, set_ptr: *mut crate::heap::MapData, key_bits: u64) {
    let inserted = unsafe { (*set_ptr).add_if_absent(Value::Number(f64::from_bits(key_bits))) };
    if inserted {
        let c = unsafe { &mut *ctx };
        let rt = unsafe { &mut *c.rt };
        rt.heap.bytes += 48;
    }
}

/// Direct Tier-2A leaf helper for `set.add(small_int)` (`0 <= idx < INT_BITS_MAX`).
pub unsafe extern "C" fn jit_set_add_small_int(ctx: *mut JitCtx, set_ptr: *mut crate::heap::MapData, idx: usize) {
    let inserted = unsafe { (*set_ptr).add_if_absent_small_int(idx) };
    if inserted {
        let c = unsafe { &mut *ctx };
        let rt = unsafe { &mut *c.rt };
        rt.heap.bytes += 48;
    }
}

/// Direct Tier-2A leaf helper for `map.delete(small_int)` / `set.delete(small_int)` (`0 <= idx < INT_BITS_MAX`).
pub unsafe extern "C" fn jit_map_delete_small_int(map_ptr: *mut crate::heap::MapData, idx: usize) -> u32 {
    u32::from(unsafe { (*map_ptr).delete_small_int(idx) })
}

/// Direct Tier-2A leaf helper for `set.add(prefix_const + u32_key)` — zero `JsStr` alloc on hit.
pub unsafe extern "C" fn jit_set_add_prefix_u32(
    ctx: *mut JitCtx,
    set_ptr: *mut crate::heap::MapData,
    prefix_and_key: u64,
) {
    let c = unsafe { &mut *ctx };
    let const_idx = (prefix_and_key >> 32) as usize;
    let key_u32 = prefix_and_key as u32;
    if let Value::String(prefix) = unsafe { &*c.consts_ptr.add(const_idx) } {
        let inserted = unsafe { (*set_ptr).add_if_absent_prefix_u32(prefix.as_slice(), key_u32) };
        if inserted {
            let rt = unsafe { &mut *c.rt };
            rt.heap.bytes += 48;
        }
    }
}

/// Materializes `consts[const_idx] + u32_key` as a `Value::String` into `*dst` during Tier-2A deopt.
pub unsafe extern "C" fn jit_materialize_prefix_u32(ctx: *mut JitCtx, dst: *mut Value, prefix_and_key: u64) {
    let c = unsafe { &*ctx };
    let const_idx = (prefix_and_key >> 32) as usize;
    let key_u32 = prefix_and_key as u32;
    let v = if let Value::String(prefix) = unsafe { &*c.consts_ptr.add(const_idx) } {
        Value::String(JsStr::from_prefix_u32(prefix.as_slice(), key_u32))
    } else {
        Value::Undefined
    };
    unsafe { dst.write(v) };
}

/// Pre-header helper for `HoistKind::AsciiStr`: flattens a `Value::String` and writes `(units_ptr, len)`.
pub unsafe extern "C" fn jit_str_units_ptr(val_ptr: *const Value, out: *mut [usize; 2]) -> u32 {
    if let Value::String(s) = unsafe { &*val_ptr } {
        let slice = s.as_slice();
        unsafe {
            (*out)[0] = slice.as_ptr() as usize;
            (*out)[1] = slice.len();
        }
        1
    } else {
        0
    }
}

/// Thin SSE2 fallback helpers for `Math.floor` / `Math.ceil` / `Math.trunc` when SSE4.1 is unavailable.
pub extern "C" fn jit_math_floor(x: f64) -> f64 {
    x.floor()
}
pub extern "C" fn jit_math_ceil(x: f64) -> f64 {
    x.ceil()
}
pub extern "C" fn jit_math_trunc(x: f64) -> f64 {
    x.trunc()
}

/// Helper for `Op::Call(argc)`. Runs native calls or nested JS calls directly without exiting JIT.
/// If Rust nesting depth approaches `MAX_NATIVE_DEPTH`, cleanly bails out at `pc` so the iterative
/// interpreter loop handles arbitrarily deep JS recursion up to `MAX_FRAMES`.
pub unsafe extern "C" fn jit_call_op(ctx: *mut JitCtx, pc: usize, argc: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    let n = argc as usize;
    // Zero-sync fast paths for non-GC-allocating, non-reentrant leaf calls (`upval_fast`, `Map.set`,
    // `Map.get`, `Map.has`, `Array.push`, `Set.add`, `Set.has`). Skips `sync_to_rt`/`refresh_from_rt`
    // and full frame setup completely when no limits/GC trigger are pending.
    if c.has_steps == 0 && c.val_len >= c.stack_base + n + 2 {
        let rt = unsafe { &mut *c.rt };
        if !rt.terminated && rt.deadline.is_none() && rt.memory_limit.is_none() && rt.heap.allocated < rt.heap.threshold {
            let callee_idx = c.val_len - n - 2;
            let callee_ptr = unsafe { c.val_ptr.add(callee_idx) };
            if let Value::Object(fo) = unsafe { &*callee_ptr } {
                let fo = *fo;
                enum FastCallee {
                    UpvalFast,
                    DirectJit(crate::jit::abi::JitEntryFn, std::rc::Rc<crate::bytecode::FuncProto>, crate::heap::EnvId, u16),
                    Native(usize),
                    Other,
                }
                let fast_callee = match &rt.heap.get(fo).kind {
                    Kind::Closure(cl) => {
                        if cl.proto.upval_fast.is_some() {
                            FastCallee::UpvalFast
                        } else if cl.proto.fast_reg_call
                            && !cl.proto.env_local
                            && cl.realm == rt.realm
                            && n <= cl.proto.param_slots.len()
                            && rt.native_depth + 16 < MAX_NATIVE_DEPTH
                            && rt.frames.len() < crate::interp::MAX_FRAMES
                            && ((rt.tick.wrapping_add(1)) & 0x3ff) != 0
                        {
                            let direct_entry = match &*cl.proto.jit.borrow() {
                                crate::jit::JitState::Compiled(cf) if cf.opt_fn.is_none() => Some(cf.entry_fn()),
                                _ => None,
                            };
                            if let Some(entry) = direct_entry {
                                let this_slot = unsafe { &*c.val_ptr.add(callee_idx + 1) };
                                let can_fast_this = cl.proto.kind == crate::ast::FuncKind::Arrow
                                    || cl.proto.strict
                                    || matches!(this_slot, Value::Undefined | Value::Null | Value::Object(_));
                                if can_fast_this {
                                    FastCallee::DirectJit(entry, cl.proto.clone(), cl.env, cl.realm)
                                } else {
                                    FastCallee::Other
                                }
                            } else {
                                FastCallee::Other
                            }
                        } else {
                            FastCallee::Other
                        }
                    }
                    Kind::Native(nat) if nat.special == 0 => {
                        if let crate::heap::NativeFn::Ptr(p) = nat.f {
                            FastCallee::Native(p as *const () as usize)
                        } else {
                            FastCallee::Other
                        }
                    }
                    _ => FastCallee::Other,
                };
                match fast_callee {
                    FastCallee::UpvalFast => {
                        let this_val = unsafe { (*c.val_ptr.add(callee_idx + 1)).clone() };
                        if let Some(val) = rt.eval_upval_fast(fo, &this_val) {
                            unsafe {
                                for i in 1..(n + 2) {
                                    std::ptr::drop_in_place(c.val_ptr.add(callee_idx + i));
                                }
                                callee_ptr.write(val);
                            }
                            c.val_len = callee_idx + 1;
                            return 0;
                        }
                    }
                    FastCallee::DirectJit(entry, code, parent_env, realm) => {
                        rt.tick = rt.tick.wrapping_add(1);
                        let this_val = if code.kind == crate::ast::FuncKind::Arrow {
                            unsafe { std::ptr::drop_in_place(c.val_ptr.add(callee_idx + 1)) };
                            Value::Object(rt.global)
                        } else if code.strict {
                            unsafe { c.val_ptr.add(callee_idx + 1).read() }
                        } else {
                            match unsafe { c.val_ptr.add(callee_idx + 1).read() } {
                                Value::Undefined | Value::Null => Value::Object(rt.global),
                                obj => obj,
                            }
                        };
                        let nregs = code.nregs as usize;
                        let nparams = code.param_slots.len();
                        let rb = rt.heap.reg_stack.len();
                        if nregs > 0 {
                            if rt.heap.reg_stack.capacity() - rb < nregs {
                                rt.heap.reg_stack.reserve(nregs);
                            }
                            unsafe {
                                let vp = c.val_ptr.add(callee_idx + 2);
                                let rp = rt.heap.reg_stack.as_mut_ptr().add(rb);
                                for i in 0..n {
                                    rp.add(i).write(Some(vp.add(i).read()));
                                }
                                for i in n..nparams {
                                    rp.add(i).write(Some(Value::Undefined));
                                }
                                for i in nparams..nregs {
                                    rp.add(i).write(None);
                                }
                                rt.heap.reg_stack.set_len(rb + nregs);
                            }
                        }
                        // Commit caller stack length so GC / nested helpers never see moved-out args.
                        unsafe { rt.heap.val_stack.set_len(callee_idx) };
                        if let Some(pf) = rt.frames.last_mut() {
                            pf.pc = pc + 1;
                        }
                        let base = rt.frames.len();
                        let handler_base = rt.heap.handler_stack.len();
                        let consts_ptr = code.consts.as_ptr();
                        let ics_ptr = code.ics.as_ptr();
                        let entry_pc = code.entry_pc;
                        rt.frames.push(crate::interp::Frame {
                            code,
                            pc: entry_pc,
                            frame_base: callee_idx as u32,
                            arg_base: callee_idx as u32,
                            argc: 0,
                            stack_base: callee_idx as u32,
                            reg_base: rb as u32,
                            handler_base: handler_base as u32,
                            env: parent_env,
                            func: Some(fo),
                            this: this_val,
                            new_target: Value::Undefined,
                            ret: Value::Undefined,
                            is_construct: false,
                            gen_obj: None,
                            in_delegate: false,
                            realm,
                            caller_realm: realm,
                        });
                        let this_ptr: *const Value = &rt.frames[base].this;
                        let child_regs_ptr = if rb < rt.heap.reg_stack.len() {
                            unsafe { rt.heap.reg_stack.as_mut_ptr().add(rb) }
                        } else {
                            rt.heap.reg_stack.as_mut_ptr()
                        };
                        let mut child_ctx = JitCtx {
                            rt: c.rt,
                            regs_ptr: child_regs_ptr,
                            val_ptr: c.val_ptr,
                            val_len: callee_idx,
                            val_cap: c.val_cap,
                            stack_base: callee_idx,
                            reg_base: rb,
                            consts_ptr,
                            tbase: c.tbase,
                            tick: 256,
                            exit_kind: crate::jit::abi::EXIT_RETURN,
                            exit_pc: 0,
                            has_steps: 0,
                            _pad: 0,
                            objs_ptr: c.objs_ptr,
                            objs_len: c.objs_len,
                            ics_ptr,
                            this_ptr,
                            envs_ptr: c.envs_ptr,
                            envs_len: c.envs_len,
                            cur_env: parent_env.0,
                            global_obj: c.global_obj,
                            global_lex_gen: c.global_lex_gen,
                            html_dda: c.html_dda,
                            global_set_ic_ptr: c.global_set_ic_ptr,
                            thrown: None,
                        };
                        rt.native_depth += 1;
                        unsafe { entry(&mut child_ctx) };
                        match child_ctx.exit_kind {
                            crate::jit::abi::EXIT_RETURN => {
                                rt.native_depth -= 1;
                                let v = if child_ctx.val_len > callee_idx {
                                    let top = child_ctx.val_len - 1;
                                    let v = unsafe { child_ctx.val_ptr.add(top).read() };
                                    for i in callee_idx..top {
                                        unsafe { std::ptr::drop_in_place(child_ctx.val_ptr.add(i)) };
                                    }
                                    v
                                } else {
                                    Value::Undefined
                                };
                                unsafe {
                                    child_ctx.val_ptr.add(callee_idx).write(v);
                                    rt.heap.val_stack.set_len(callee_idx + 1);
                                }
                                if rt.heap.reg_stack.len() != rb {
                                    rt.heap.reg_stack.truncate(rb);
                                }
                                if rt.heap.handler_stack.len() != handler_base {
                                    rt.heap.handler_stack.truncate(handler_base);
                                }
                                rt.frames.truncate(base);
                                c.val_ptr = child_ctx.val_ptr;
                                c.val_len = callee_idx + 1;
                                c.val_cap = child_ctx.val_cap;
                                c.objs_ptr = child_ctx.objs_ptr;
                                c.objs_len = child_ctx.objs_len;
                                c.envs_ptr = child_ctx.envs_ptr;
                                c.envs_len = child_ctx.envs_len;
                                c.global_lex_gen = child_ctx.global_lex_gen;
                                c.has_steps = child_ctx.has_steps;
                                c.regs_ptr = if c.reg_base < rt.heap.reg_stack.len() {
                                    unsafe { rt.heap.reg_stack.as_mut_ptr().add(c.reg_base) }
                                } else {
                                    rt.heap.reg_stack.as_mut_ptr()
                                };
                                c.this_ptr = &rt.frames[base - 1].this;
                                return 0;
                            }
                            crate::jit::abi::EXIT_BAILOUT => {
                                unsafe { rt.heap.val_stack.set_len(child_ctx.val_len) };
                                rt.frames[base].pc = child_ctx.exit_pc;
                                let r = rt.run(base);
                                rt.native_depth -= 1;
                                let res = r.map(|v| rt.heap.val_stack.fpush(v));
                                return unsafe { finish_result(c, res) };
                            }
                            _ => {
                                unsafe { rt.heap.val_stack.set_len(child_ctx.val_len) };
                                let err = child_ctx.thrown.take().unwrap_or(Value::Undefined);
                                let res = if let Err(e) = rt.handle_throw(err, base) {
                                    rt.native_depth -= 1;
                                    Err(e)
                                } else {
                                    let r = rt.run(base);
                                    rt.native_depth -= 1;
                                    r.map(|v| rt.heap.val_stack.fpush(v))
                                };
                                return unsafe { finish_result(c, res) };
                            }
                        }
                    }
                    FastCallee::Native(fptr) => {
                        {
                            if n == 2 && fptr == crate::builtins::collections::map_set as *const () as usize {
                                let this_ptr = unsafe { c.val_ptr.add(callee_idx + 1) };
                                if let Value::Object(map_id) = unsafe { &*this_ptr } {
                                    let map_id = *map_id;
                                    if matches!(&rt.heap.get(map_id).kind, Kind::Map(_)) {
                                        let k = unsafe { c.val_ptr.add(callee_idx + 2).read() };
                                        let v = unsafe { c.val_ptr.add(callee_idx + 3).read() };
                                        let inserted = match &mut rt.heap.get_mut(map_id).kind {
                                            Kind::Map(m) => m.set(k, v),
                                            _ => unreachable!(),
                                        };
                                        if inserted {
                                            rt.heap.bytes += 80;
                                        }
                                        unsafe {
                                            callee_ptr.write(Value::Object(map_id));
                                        }
                                        c.val_len = callee_idx + 1;
                                        return 0;
                                    }
                                }
                            } else if n == 1 {
                                if fptr == crate::builtins::array::push as *const () as usize {
                                    let this_ptr = unsafe { c.val_ptr.add(callee_idx + 1) };
                                    if let Value::Object(arr_id) = unsafe { &*this_ptr } {
                                        let arr_id = *arr_id;
                                        let can_fast = !crate::builtins::array::proto_has_indices(rt, arr_id) && {
                                            let obj = rt.heap.get(arr_id);
                                            obj.extensible
                                                && matches!(&obj.kind, Kind::Array(a) if a.sparse == 0 && a.len_writable && a.elems.len() == a.len as usize && (a.len as usize + 1) < u32::MAX as usize)
                                        };
                                        if can_fast {
                                            let v = unsafe { c.val_ptr.add(callee_idx + 2).read() };
                                            let new_len = match &mut rt.heap.get_mut(arr_id).kind {
                                                Kind::Array(a) => {
                                                    a.elems.push(Some(v));
                                                    a.len += 1;
                                                    a.len
                                                }
                                                _ => unreachable!(),
                                            };
                                            rt.heap.bytes += 16;
                                            unsafe {
                                                callee_ptr.write(Value::Number(new_len as f64));
                                            }
                                            c.val_len = callee_idx + 1;
                                            return 0;
                                        }
                                    }
                                } else if fptr == crate::builtins::collections::map_get as *const () as usize {
                                    let this_ptr = unsafe { c.val_ptr.add(callee_idx + 1) };
                                    if let Value::Object(map_id) = unsafe { &*this_ptr } {
                                    let map_id = *map_id;
                                        if matches!(&rt.heap.get(map_id).kind, Kind::Map(_)) {
                                            let k = unsafe { c.val_ptr.add(callee_idx + 2).read() };
                                            let out = match &rt.heap.get(map_id).kind {
                                                Kind::Map(m) => m.get(&k).cloned().unwrap_or(Value::Undefined),
                                                _ => unreachable!(),
                                            };
                                            drop(k);
                                            unsafe {
                                                callee_ptr.write(out);
                                            }
                                            c.val_len = callee_idx + 1;
                                            return 0;
                                        }
                                    }
                                } else if fptr == crate::builtins::collections::map_has as *const () as usize {
                                    let this_ptr = unsafe { c.val_ptr.add(callee_idx + 1) };
                                    if let Value::Object(map_id) = unsafe { &*this_ptr } {
                                    let map_id = *map_id;
                                        if matches!(&rt.heap.get(map_id).kind, Kind::Map(_)) {
                                            let k = unsafe { c.val_ptr.add(callee_idx + 2).read() };
                                            let out = match &rt.heap.get(map_id).kind {
                                                Kind::Map(m) => m.has(&k),
                                                _ => unreachable!(),
                                            };
                                            drop(k);
                                            unsafe {
                                                callee_ptr.write(Value::Bool(out));
                                            }
                                            c.val_len = callee_idx + 1;
                                            return 0;
                                        }
                                    }
                                } else if fptr == crate::builtins::collections::set_add as *const () as usize {
                                    let this_ptr = unsafe { c.val_ptr.add(callee_idx + 1) };
                                    if let Value::Object(set_id) = unsafe { &*this_ptr } {
                                        let set_id = *set_id;
                                        if matches!(&rt.heap.get(set_id).kind, Kind::Set(_)) {
                                            let k = unsafe { c.val_ptr.add(callee_idx + 2).read() };
                                            let inserted = match &mut rt.heap.get_mut(set_id).kind {
                                                Kind::Set(m) => m.add_if_absent(k),
                                                _ => unreachable!(),
                                            };
                                            if inserted {
                                                rt.heap.bytes += 80;
                                            }
                                            unsafe {
                                                callee_ptr.write(Value::Object(set_id));
                                            }
                                            c.val_len = callee_idx + 1;
                                            return 0;
                                        }
                                    }
                                } else if fptr == crate::builtins::collections::set_has as *const () as usize {
                                    let this_ptr = unsafe { c.val_ptr.add(callee_idx + 1) };
                                    if let Value::Object(set_id) = unsafe { &*this_ptr } {
                                        let set_id = *set_id;
                                        if matches!(&rt.heap.get(set_id).kind, Kind::Set(_)) {
                                            let k = unsafe { c.val_ptr.add(callee_idx + 2).read() };
                                            let out = match &rt.heap.get(set_id).kind {
                                                Kind::Set(m) => m.has(&k),
                                                _ => unreachable!(),
                                            };
                                            drop(k);
                                            unsafe {
                                                callee_ptr.write(Value::Bool(out));
                                            }
                                            c.val_len = callee_idx + 1;
                                            return 0;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    let tbase = c.tbase;
    let rt = unsafe { c.sync_to_rt() };
    // Avoid exhausting the Rust stack on deep JS recursion: bail out to iterative `run_inner`.
    if rt.native_depth + 16 >= MAX_NATIVE_DEPTH {
        unsafe { c.refresh_from_rt() };
        c.exit_kind = EXIT_BAILOUT;
        c.exit_pc = pc;
        return 1;
    }
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        rt.tick = rt.tick.wrapping_add(1);
        if rt.tick & 0x3ff == 0 || rt.heap.allocated >= rt.heap.threshold || rt.steps_left.is_some() {
            rt.tick = rt.tick.wrapping_sub(1);
            rt.jit_safepoint_inner(tbase)?;
        }
        let n = argc as usize;
        let base = rt.frames.len();
        let stack_base = rt.frames[base - 1].stack_base as usize;
        let slen = rt.heap.val_stack.len();
        // Peek callee kind once so hot native calls (`Map.set`, `Array.push`, etc.) skip closure checks.
        let is_closure = slen >= stack_base + n + 2
            && matches!(rt.heap.val_stack[slen - n - 2], Value::Object(fo) if matches!(rt.heap.get(fo).kind, Kind::Closure(_)));
        if is_closure {
            if rt.try_call_upval_fast(n)? {
                return Ok(());
            }
            if let Some(v) = rt.try_call_opt_fn_stack(n) {
                rt.heap.val_stack.fpush(v);
                return Ok(());
            }
            if rt.call_closure_fast(n)? {
            // Fast path: if callee is already JIT-compiled and simple, invoke it directly without `run()`/`run_inner()`.
            let direct_entry = {
                let f = &rt.frames[base];
                if !f.code.env_local && !f.is_construct && f.caller_realm == rt.realm {
                    match &*f.code.jit.borrow() {
                        crate::jit::JitState::Compiled(cf) => Some(cf.entry_fn()),
                        _ => None,
                    }
                } else {
                    None
                }
            };
            if let Some(entry) = direct_entry {
                rt.native_depth += 1;
                let mut child_ctx = JitCtx::from_runtime(rt, tbase);
                unsafe {
                    entry(&mut child_ctx);
                    rt.heap.val_stack.set_len(child_ctx.val_len);
                }
                match child_ctx.exit_kind {
                    crate::jit::abi::EXIT_RETURN => {
                        rt.native_depth -= 1;
                        let f = &rt.frames[base];
                        let stack_base = f.stack_base as usize;
                        let frame_base = f.frame_base as usize;
                        let reg_base = f.reg_base as usize;
                        let handler_base = f.handler_base as usize;
                        let v = if rt.heap.val_stack.len() > stack_base {
                            rt.heap.val_stack.pop().unwrap()
                        } else {
                            Value::Undefined
                        };
                        rt.heap.val_stack.truncate(frame_base);
                        if rt.heap.reg_stack.len() != reg_base {
                            rt.heap.reg_stack.truncate(reg_base);
                        }
                        if rt.heap.handler_stack.len() != handler_base {
                            rt.heap.handler_stack.truncate(handler_base);
                        }
                        rt.frames.truncate(base);
                        rt.heap.val_stack.fpush(v);
                        return Ok(());
                    }
                    crate::jit::abi::EXIT_BAILOUT => {
                        rt.frames[base].pc = child_ctx.exit_pc;
                        let r = rt.run(base);
                        rt.native_depth -= 1;
                        let v = r?;
                        rt.heap.val_stack.fpush(v);
                        return Ok(());
                    }
                    _ => {
                        let err = child_ctx.thrown.take().unwrap_or(Value::Undefined);
                        if let Err(e) = rt.handle_throw(err, base) {
                            rt.native_depth -= 1;
                            return Err(e);
                        }
                        let r = rt.run(base);
                        rt.native_depth -= 1;
                        let v = r?;
                        rt.heap.val_stack.fpush(v);
                        return Ok(());
                    }
                }
            }
            rt.native_depth += 1;
            let r = rt.run(base);
            rt.native_depth -= 1;
            let v = r?;
            rt.heap.val_stack.fpush(v);
            return Ok(());
            }
        }
        // Fast path for plain native calls with <= 8 args.
        if n <= 8 && slen >= stack_base + n + 2 && !rt.terminated {
            if let Value::Object(fo) = rt.heap.val_stack[slen - n - 2] {
                let nat_ptr = match &rt.heap.get(fo).kind {
                    Kind::Native(nat) if nat.special == 0 => match nat.f {
                        crate::heap::NativeFn::Ptr(p) => Some(p as *const () as usize),
                        _ => Some(0),
                    },
                    _ => None,
                };
                if let Some(fptr) = nat_ptr {
                    // Ultra-fast inline native dispatch for hot collection/array ops (skips `call_native` overhead).
                    if n == 2 && fptr == crate::builtins::collections::map_set as *const () as usize {
                        if let Value::Object(map_id) = rt.heap.val_stack[slen - 3] {
                            if matches!(&rt.heap.get(map_id).kind, Kind::Map(_)) {
                                let v = rt.heap.val_stack.pop().unwrap();
                                let k = rt.heap.val_stack.pop().unwrap();
                                let this = rt.heap.val_stack.pop().unwrap();
                                rt.heap.val_stack.pop(); // callee
                                let inserted = match &mut rt.heap.get_mut(map_id).kind {
                                    Kind::Map(m) => m.set(k, v),
                                    _ => unreachable!(),
                                };
                                if inserted {
                                    rt.charge(80);
                                    if rt.terminated {
                                        return Err(Value::Undefined);
                                    }
                                }
                                rt.heap.val_stack.fpush(this);
                                return Ok(());
                            }
                        }
                    } else if n == 1 {
                        if fptr == crate::builtins::array::push as *const () as usize {
                            if let Value::Object(arr_id) = rt.heap.val_stack[slen - 2] {
                                // As in `Array.prototype.push` itself: an index on the prototype
                                // chain (a setter on `Array.prototype[n]`, say) must be [[Set]]
                                // through, and it may freeze the array before `length` is set.
                                let can_fast = !crate::builtins::array::proto_has_indices(rt, arr_id) && {
                                    let obj = rt.heap.get(arr_id);
                                    obj.extensible
                                        && matches!(&obj.kind, Kind::Array(a) if a.sparse == 0 && a.len_writable && a.elems.len() == a.len as usize && (a.len as usize + 1) < u32::MAX as usize)
                                };
                                if can_fast {
                                    let v = rt.heap.val_stack.pop().unwrap();
                                    rt.heap.val_stack.pop(); // this (arr_id)
                                    rt.heap.val_stack.pop(); // callee (push)
                                    let new_len = match &mut rt.heap.get_mut(arr_id).kind {
                                        Kind::Array(a) => {
                                            a.elems.push(Some(v));
                                            a.len += 1;
                                            a.len
                                        }
                                        _ => unreachable!(),
                                    };
                                    rt.charge(16);
                                    if rt.terminated {
                                        return Err(Value::Undefined);
                                    }
                                    rt.heap.val_stack.fpush(Value::Number(new_len as f64));
                                    return Ok(());
                                }
                            }
                        } else if fptr == crate::builtins::collections::map_get as *const () as usize {
                            if let Value::Object(map_id) = rt.heap.val_stack[slen - 2] {
                                if matches!(&rt.heap.get(map_id).kind, Kind::Map(_)) {
                                    let k = rt.heap.val_stack.pop().unwrap();
                                    rt.heap.val_stack.pop(); // this
                                    rt.heap.val_stack.pop(); // callee
                                    let out = match &rt.heap.get(map_id).kind {
                                        Kind::Map(m) => m.get(&k).cloned().unwrap_or(Value::Undefined),
                                        _ => unreachable!(),
                                    };
                                    rt.heap.val_stack.fpush(out);
                                    return Ok(());
                                }
                            }
                        } else if fptr == crate::builtins::collections::map_has as *const () as usize {
                            if let Value::Object(map_id) = rt.heap.val_stack[slen - 2] {
                                if matches!(&rt.heap.get(map_id).kind, Kind::Map(_)) {
                                    let k = rt.heap.val_stack.pop().unwrap();
                                    rt.heap.val_stack.pop(); // this
                                    rt.heap.val_stack.pop(); // callee
                                    let out = match &rt.heap.get(map_id).kind {
                                        Kind::Map(m) => m.has(&k),
                                        _ => unreachable!(),
                                    };
                                    rt.heap.val_stack.fpush(Value::Bool(out));
                                    return Ok(());
                                }
                            }
                        } else if fptr == crate::builtins::collections::set_add as *const () as usize {
                            if let Value::Object(set_id) = rt.heap.val_stack[slen - 2] {
                                if matches!(&rt.heap.get(set_id).kind, Kind::Set(_)) {
                                    let k = rt.heap.val_stack.pop().unwrap();
                                    let this = rt.heap.val_stack.pop().unwrap();
                                    rt.heap.val_stack.pop(); // callee
                                    let inserted = match &mut rt.heap.get_mut(set_id).kind {
                                        Kind::Set(m) => m.add_if_absent(k),
                                        _ => unreachable!(),
                                    };
                                    if inserted {
                                        rt.charge(80);
                                        if rt.terminated {
                                            return Err(Value::Undefined);
                                        }
                                    }
                                    rt.heap.val_stack.fpush(this);
                                    return Ok(());
                                }
                            }
                        } else if fptr == crate::builtins::collections::set_has as *const () as usize {
                            if let Value::Object(set_id) = rt.heap.val_stack[slen - 2] {
                                if matches!(&rt.heap.get(set_id).kind, Kind::Set(_)) {
                                    let k = rt.heap.val_stack.pop().unwrap();
                                    rt.heap.val_stack.pop(); // this
                                    rt.heap.val_stack.pop(); // callee
                                    let out = match &rt.heap.get(set_id).kind {
                                        Kind::Set(m) => m.has(&k),
                                        _ => unreachable!(),
                                    };
                                    rt.heap.val_stack.fpush(Value::Bool(out));
                                    return Ok(());
                                }
                            }
                        }
                    }
                    let mut buf = [
                        Value::Undefined, Value::Undefined, Value::Undefined, Value::Undefined,
                        Value::Undefined, Value::Undefined, Value::Undefined, Value::Undefined,
                    ];
                    for i in (0..n).rev() {
                        buf[i] = rt.heap.val_stack.pop().unwrap();
                    }
                    let this = rt.heap.val_stack.pop().unwrap();
                    rt.heap.val_stack.pop(); // callee
                    let v = rt.call_native(fo, &this, &buf[..n], Value::Undefined)?;
                    rt.heap.val_stack.fpush(v);
                    return Ok(());
                }
            }
        }
        // General fallback (bound, proxy, apply/call, >4 args, non-callable error).
        let mut args = Vec::with_capacity(n);
        let avail = rt.heap.val_stack.len() - stack_base;
        let n = n.min(avail);
        args.resize(n, Value::Undefined);
        for slot in args.iter_mut().rev() {
            *slot = rt.heap.val_stack.pop().unwrap();
        }
        let this = if rt.heap.val_stack.len() > stack_base { rt.heap.val_stack.pop().unwrap() } else { Value::Undefined };
        let callee = if rt.heap.val_stack.len() > stack_base { rt.heap.val_stack.pop().unwrap() } else { Value::Undefined };
        if !rt.is_callable(&callee) {
            return Err(rt.jit_call_not_callable(&callee));
        }
        rt.native_depth += 1;
        let r = rt.call_value(&callee, &this, &args);
        rt.native_depth -= 1;
        let v = r?;
        rt.heap.val_stack.fpush(v);
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::New(argc)`.
pub unsafe extern "C" fn jit_new_op(ctx: *mut JitCtx, pc: usize, argc: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    let tbase = c.tbase;
    let rt = unsafe { c.sync_to_rt() };
    if rt.native_depth + 16 >= MAX_NATIVE_DEPTH {
        unsafe { c.refresh_from_rt() };
        c.exit_kind = EXIT_BAILOUT;
        c.exit_pc = pc;
        return 1;
    }
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        rt.jit_safepoint_inner(tbase)?;
        let n = argc as usize;
        let base = rt.frames.len();
        if rt.construct_closure_fast(n)? {
            rt.native_depth += 1;
            let r = rt.run(base);
            rt.native_depth -= 1;
            let v = r?;
            rt.heap.val_stack.fpush(v);
            return Ok(());
        }
        let stack_base = rt.frames[base - 1].stack_base as usize;
        let avail = rt.heap.val_stack.len() - stack_base;
        let n = n.min(avail);
        let mut args = vec![Value::Undefined; n];
        for slot in args.iter_mut().rev() {
            *slot = rt.heap.val_stack.pop().unwrap();
        }
        let callee = if rt.heap.val_stack.len() > stack_base { rt.heap.val_stack.pop().unwrap() } else { Value::Undefined };
        if !rt.is_constructor(&callee) {
            let name = rt.frames.last().and_then(|f| f.code.call_name(f.pc.saturating_sub(1)).map(str::to_owned));
            if let Some(n) = name {
                return Err(rt.type_error(&format!("{n} is not a constructor")));
            }
        }
        rt.native_depth += 1;
        let r = rt.construct_value(&callee, &args, Some(&callee));
        rt.native_depth -= 1;
        let v = r?;
        rt.heap.val_stack.fpush(v);
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::Case(t)`: pops `test`, compares strictly with discriminant `d`.
/// If equal, also pops `d` and returns `1` (jump to `t`); else leaves `d` and returns `0`.
pub unsafe extern "C" fn jit_case(ctx: *mut JitCtx) -> u32 {
    let c = unsafe { &mut *ctx };
    if c.val_len >= c.stack_base + 2 {
        let p = unsafe { c.val_ptr.add(c.val_len - 2) };
        let test = unsafe { p.add(1).read() };
        let eq = crate::interp::Runtime::strict_equals(unsafe { &*p }, &test);
        drop(test);
        if eq {
            unsafe { std::ptr::drop_in_place(p) };
            c.val_len -= 2;
            return 1;
        } else {
            c.val_len -= 1;
            return 0;
        }
    }
    let rt = unsafe { c.sync_to_rt() };
    let stack_base = rt.frames.last().map(|f| f.stack_base as usize).unwrap_or(0);
    let test = if rt.heap.val_stack.len() > stack_base {
        rt.heap.val_stack.pop().unwrap()
    } else {
        Value::Undefined
    };
    let d = if rt.heap.val_stack.len() > stack_base {
        rt.heap.val_stack.last().unwrap()
    } else {
        &Value::Undefined
    };
    let eq = crate::interp::Runtime::strict_equals(d, &test);
    if eq && rt.heap.val_stack.len() > stack_base {
        rt.heap.val_stack.pop();
    }
    unsafe { c.refresh_from_rt() };
    u32::from(eq)
}

/// Helper for `Op::Throw`.
pub unsafe extern "C" fn jit_throw(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let v = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
    rt.last_throw = rt.current_pos();
    unsafe { finish_result(c, Err(v)) }
}

/// Helper for `Op::SetRet`.
pub unsafe extern "C" fn jit_set_ret(ctx: *mut JitCtx) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    let v = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
    if let Some(f) = rt.frames.last_mut() {
        f.ret = v;
    }
    unsafe { c.refresh_from_rt() };
}

/// Tier-2 leaf helper for flushing a deferred numeric `Op::SetRet` to `frame.ret` on loop exit/deopt/safepoint.
pub unsafe extern "C" fn jit_set_ret_num(ctx: *mut JitCtx, val_bits: u64) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { &mut *c.rt };
    if let Some(f) = rt.frames.last_mut() {
        f.ret = Value::Number(f64::from_bits(val_bits));
    }
}

/// Lazy Tier-2 loop compilation & dispatch hook for loops whose live register values were not yet
/// initialized when `compile_proto` first ran (e.g. a second loop after an earlier hot loop).
pub unsafe extern "C" fn jit_try_lazy_opt_loop(ctx: *mut JitCtx, packed: u64) {
    let c = unsafe { &mut *ctx };
    let header_pc = packed as u32;
    let back_pc = (packed >> 32) as u32;
    let rt = unsafe { &*c.rt };
    let Some(frame) = rt.frames.last() else {
        c.exit_kind = EXIT_BAILOUT;
        c.exit_pc = header_pc as usize;
        return;
    };
    let proto = frame.code.clone();
    let reg_base = frame.reg_base as usize;

    let cached: Option<Option<crate::jit::abi::JitEntryFn>> = {
        let jit_ref = proto.jit.borrow();
        match &*jit_ref {
            crate::jit::JitState::Compiled(cf) => cf
                .lazy_opt_loops
                .borrow()
                .iter()
                .find(|&&(hp, _)| hp == header_pc)
                .map(|(_, ol)| ol.as_ref().map(|l| l.entry_fn())),
            _ => Some(None),
        }
    };

    let entry_fn = match cached {
        Some(fp) => fp,
        None => {
            let compiled = crate::jit::opt::try_compile_single_loop(
                &proto,
                rt,
                reg_base,
                header_pc as usize,
                back_pc as usize,
            );
            let fp = compiled.as_ref().map(|l| l.entry_fn());
            let jit_ref = proto.jit.borrow();
            if let crate::jit::JitState::Compiled(cf) = &*jit_ref {
                let mut lazy = cf.lazy_opt_loops.borrow_mut();
                if !lazy.iter().any(|&(hp, _)| hp == header_pc) {
                    lazy.push((header_pc, compiled));
                }
            }
            fp
        }
    };

    if let Some(fp) = entry_fn {
        unsafe { fp(ctx) };
    } else {
        c.exit_kind = EXIT_BAILOUT;
        c.exit_pc = header_pc as usize;
    }
}

/// Helper for `Op::GetRet`.
pub unsafe extern "C" fn jit_get_ret(ctx: *mut JitCtx) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    let v = rt.frames.last().map(|f| f.ret.clone()).unwrap_or(Value::Undefined);
    rt.heap.val_stack.fpush(v);
    unsafe { c.refresh_from_rt() };
}

/// Helper for `Op::ReturnRet`: moves `frame.ret` onto `val_stack` so `EXIT_RETURN` returns it.
pub unsafe extern "C" fn jit_return_ret(ctx: *mut JitCtx) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    let v = rt
        .frames
        .last_mut()
        .map(|f| std::mem::replace(&mut f.ret, Value::Undefined))
        .unwrap_or(Value::Undefined);
    rt.heap.val_stack.fpush(v);
    unsafe { c.refresh_from_rt() };
}

/// Helper for `Op::ForInStart`.
pub unsafe extern "C" fn jit_for_in_start(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let v = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let mut keys = Vec::new();
        let obj = if v.is_nullish() {
            crate::value::ObjId(0)
        } else {
            rt.to_object(&v)?
        };
        if !v.is_nullish() {
            let mut seen: std::collections::HashSet<crate::value::PropKey> = std::collections::HashSet::new();
            let mut cur = Some(obj);
            let mut guard = 0;
            while let Some(o) = cur {
                let own = rt.own_keys(o)?;
                for k in own {
                    if matches!(k, crate::value::PropKey::Sym(_)) {
                        continue;
                    }
                    if seen.contains(&k) {
                        continue;
                    }
                    if let Some(p) = rt.get_own_property(o, k)? {
                        seen.insert(k);
                        if p.enumerable() {
                            keys.push(k);
                        }
                    }
                }
                cur = rt.get_prototype_of(o)?;
                guard += 1;
                if guard > 10_000 {
                    break;
                }
            }
        }
        let it = rt.alloc(Object::new(
            None,
            Kind::ForIn(Box::new(crate::heap::ForInData { obj, keys, pos: 0 })),
        ));
        rt.heap.val_stack.fpush(Value::Object(it));
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::ForInNext(t)`: returns `0` (pushed next key), `2` (done -> jump), or `1` (throw).
pub unsafe extern "C" fn jit_for_in_next(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    // Zero-sync fast path for ordinary own enumerable keys.
    if c.val_len > c.stack_base && c.val_len < c.val_cap {
        let top = unsafe { &*c.val_ptr.add(c.val_len - 1) };
        if let Value::Object(ito) = *top {
            let rt = unsafe { &mut *c.rt };
            let peek_next = match &rt.heap.get(ito).kind {
                Kind::ForIn(d) => {
                    if d.pos >= d.keys.len() {
                        return 2;
                    }
                    Some((d.obj, d.keys[d.pos]))
                }
                _ => return 2,
            };
            if let Some((obj, k)) = peek_next {
                let own = {
                    let o = rt.heap.get(obj);
                    matches!(o.kind, Kind::Ordinary) && !o.has_host_hooks && o.props.contains(k)
                };
                if own {
                    if let Kind::ForIn(d) = &mut rt.heap.get_mut(ito).kind {
                        d.pos += 1;
                    }
                    let kv = rt.key_to_value(k);
                    unsafe {
                        c.val_ptr.add(c.val_len).write(kv);
                    }
                    c.val_len += 1;
                    return 0;
                }
            }
        }
    }
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let stack_base = rt.frames.last().map(|f| f.stack_base as usize).unwrap_or(0);
    let slen = rt.heap.val_stack.len();
    if slen <= stack_base {
        unsafe { c.refresh_from_rt() };
        return 2;
    }
    let Value::Object(ito) = rt.heap.val_stack[slen - 1] else {
        unsafe { c.refresh_from_rt() };
        return 2;
    };
    loop {
        let (obj, k) = match &mut rt.heap.get_mut(ito).kind {
            Kind::ForIn(d) => {
                if d.pos >= d.keys.len() {
                    unsafe { c.refresh_from_rt() };
                    return 2;
                }
                d.pos += 1;
                (d.obj, d.keys[d.pos - 1])
            }
            _ => {
                unsafe { c.refresh_from_rt() };
                return 2;
            }
        };
        let own = {
            let o = rt.heap.get(obj);
            matches!(o.kind, Kind::Ordinary) && !o.has_host_hooks && o.props.contains(k)
        };
        let has = if own {
            Ok(true)
        } else {
            rt.has_property(obj, k)
        };
        match has {
            Ok(true) => {
                let kv = rt.key_to_value(k);
                rt.heap.val_stack.fpush(kv);
                unsafe { c.refresh_from_rt() };
                return 0;
            }
            Ok(false) => continue,
            Err(e) => {
                unsafe { c.refresh_from_rt() };
                c.exit_kind = EXIT_THROW;
                c.thrown = Some(e);
                return 1;
            }
        }
    }
}

/// Slow path for `Op::Plus` (`+x`).
pub unsafe extern "C" fn jit_to_number(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let a = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let n = rt.to_num(&a)?;
        rt.heap.val_stack.fpush(Value::Number(n));
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::Exp` (`a ** b`).
pub unsafe extern "C" fn jit_exp(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    if c.val_len >= c.stack_base + 2 {
        let a_ptr = unsafe { c.val_ptr.add(c.val_len - 2) };
        let b_ptr = unsafe { c.val_ptr.add(c.val_len - 1) };
        if let (Value::Number(x), Value::Number(y)) = (unsafe { &*a_ptr }, unsafe { &*b_ptr }) {
            let r = crate::interp::js_pow(*x, *y);
            unsafe { a_ptr.write(Value::Number(r)) };
            c.val_len -= 1;
            return 0;
        }
    }
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let b = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let a = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let r = match (&a, &b) {
            (Value::Number(x), Value::Number(y)) => Value::Number(crate::interp::js_pow(*x, *y)),
            _ => {
                let x = rt.to_numeric(&a)?;
                let y = rt.to_numeric(&b)?;
                rt.numeric_op(&x, &y, crate::bytecode::Op::Exp)?
            }
        };
        rt.heap.val_stack.fpush(r);
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Slow path for `Op::ToStr`.
pub unsafe extern "C" fn jit_to_str(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let a = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let s = rt.to_js_string(&a)?;
        rt.heap.val_stack.fpush(Value::String(s));
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Slow path for `Op::ToNumeric`.
pub unsafe extern "C" fn jit_to_numeric(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let a = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let n = rt.to_numeric(&a)?;
        rt.heap.val_stack.fpush(n);
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Slow path for `Op::RequireCoercible`.
pub unsafe extern "C" fn jit_require_coercible(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let stack_base = rt.frames.last().map(|f| f.stack_base as usize).unwrap_or(0);
        let v = if rt.heap.val_stack.len() > stack_base {
            rt.heap.val_stack.last().cloned().unwrap_or(Value::Undefined)
        } else {
            Value::Undefined
        };
        if v.is_nullish() {
            let d = rt.describe(&v);
            return Err(rt.type_error(&format!("Cannot destructure '{}' as it is {}.", d, d)));
        }
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::DeleteProp(name)`.
pub unsafe extern "C" fn jit_delete_prop(ctx: *mut JitCtx, pc: usize, name: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let k = crate::value::PropKey::Atom(Atom(name));
        let base_v = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let o = rt.to_object(&base_v)?;
        let ok = rt.delete(o, k)?;
        let strict = rt.frames.last().map(|f| f.code.strict).unwrap_or(false);
        if !ok && strict {
            let n = rt.interner.key_to_str(k);
            return Err(rt.type_error(&format!("Cannot delete property '{}'", n)));
        }
        rt.heap.val_stack.fpush(Value::Bool(ok));
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::DeleteElem`.
pub unsafe extern "C" fn jit_delete_elem(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let stack_base = rt.frames.last().map(|f| f.stack_base as usize).unwrap_or(0);
        let key = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let b_nullish = if rt.heap.val_stack.len() > stack_base {
            rt.heap.val_stack.last().is_none_or(Value::is_nullish)
        } else {
            true
        };
        if b_nullish {
            return Err(rt.type_error("Cannot convert undefined or null to object"));
        }
        let k = rt.to_property_key(&key)?;
        let base_v = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let o = rt.to_object(&base_v)?;
        let ok = rt.delete(o, k)?;
        let strict = rt.frames.last().map(|f| f.code.strict).unwrap_or(false);
        if !ok && strict {
            let n = rt.interner.key_to_str(k);
            return Err(rt.type_error(&format!("Cannot delete property '{}'", n)));
        }
        rt.heap.val_stack.fpush(Value::Bool(ok));
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::DefField`: `[obj key v -> obj]`.
pub unsafe extern "C" fn jit_def_field(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let stack_base = rt.frames.last().map(|f| f.stack_base as usize).unwrap_or(0);
        let v = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let key = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        if rt.heap.val_stack.len() > stack_base {
            if let Some(&Value::Object(o)) = rt.heap.val_stack.last() {
                let k = rt.to_property_key(&key)?;
                rt.create_data_property(o, k, v)?;
            }
        }
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::DefFieldKey(ic)`: `[obj v -> obj]`.
pub unsafe extern "C" fn jit_def_field_key(ctx: *mut JitCtx, pc: usize, ic: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    let ics_ptr = c.ics_ptr;
    let rt = unsafe { c.sync_to_rt() };
    let stack_base = rt.frames.last().map(|f| f.stack_base as usize).unwrap_or(0);
    let len = rt.heap.val_stack.len();
    if len >= stack_base + 2 {
        if let Value::Object(o) = rt.heap.val_stack[len - 2] {
            let e = unsafe { &*ics_ptr.add(ic as usize) };
            let oi = if (o.0 as usize) < rt.heap.objects.len() { o.0 as usize } else { 0 };
            let crate::heap::Heap { objects, val_stack, bytes, proto_epoch, .. } = &mut rt.heap;
            let obj = &mut objects[oi];
            if e.holder.get() == crate::bytecode::IC_ADD
                && obj.props.token() == e.shape.get()
                && matches!(obj.kind, Kind::Ordinary)
                && !obj.has_host_hooks
                && obj.extensible
                && obj.props.can_append()
            {
                if let Some(to) = e.extra.borrow().as_deref().and_then(|ex| ex.keep.1.as_ref()) {
                    let v = val_stack.pop().unwrap();
                    obj.props.append_shaped(to, crate::heap::Prop::data(v, crate::heap::WEC));
                    *bytes += 56;
                    if obj.is_proto {
                        *proto_epoch = proto_epoch.wrapping_add(1);
                        if *proto_epoch == 0 {
                            *proto_epoch = 1;
                        }
                    }
                    unsafe { c.refresh_from_rt() };
                    return 0;
                }
            }
        }
    }
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let name = unsafe { &*ics_ptr.add(ic as usize) }.name;
        let v = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        if rt.heap.val_stack.len() > stack_base {
            if let Some(&Value::Object(o)) = rt.heap.val_stack.last() {
                let before = rt.heap.get(o).props.token();
                rt.create_data_property(o, crate::value::PropKey::Atom(name), v)?;
                let obj = rt.heap.get(o);
                let last = obj.props.len().wrapping_sub(1);
                if let Some(to) = obj.props.shape() {
                    if obj.props.token() != before
                        && obj.props.token() == std::rc::Rc::as_ptr(to) as usize
                        && matches!(obj.kind, Kind::Ordinary)
                        && obj.props.slot_of(crate::value::PropKey::Atom(name)) == Some(last)
                        && matches!(
                            obj.props.slot(last),
                            Some(crate::heap::Prop { slot: crate::heap::Slot::Data(_), flags }) if *flags == crate::heap::WEC
                        )
                    {
                        let e = unsafe { &*ics_ptr.add(ic as usize) };
                        e.shape.set(before);
                        e.holder.set(crate::bytecode::IC_ADD);
                        e.slot.set(last as u32);
                        e.with_extra_mut(|ex| ex.keep = (None, Some(to.clone())));
                    }
                }
            }
        }
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::ObjSpread`: `[obj src -> obj]`.
pub unsafe extern "C" fn jit_obj_spread(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let stack_base = rt.frames.last().map(|f| f.stack_base as usize).unwrap_or(0);
        let src = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        if rt.heap.val_stack.len() > stack_base {
            if let Some(&Value::Object(o)) = rt.heap.val_stack.last() {
                rt.copy_data_properties(o, &src, &[])?;
            }
        }
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::ObjRest`: `[src excluded -> rest]`.
pub unsafe extern "C" fn jit_obj_rest(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let excl = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let src = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let items = rt.list_from_array_like(&excl)?;
        let mut keys = Vec::with_capacity(items.len());
        for it in items {
            keys.push(rt.to_property_key(&it)?);
        }
        let o = rt.new_plain_object();
        rt.copy_data_properties(o, &src, &keys)?;
        rt.heap.val_stack.fpush(Value::Object(o));
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::ArrayHole`: `[arr -> arr]` (increments `len` without pushing element).
pub unsafe extern "C" fn jit_array_hole(ctx: *mut JitCtx) {
    let c = unsafe { &mut *ctx };
    if c.val_len > c.stack_base {
        let top = unsafe { &*c.val_ptr.add(c.val_len - 1) };
        if let Value::Object(a) = *top {
            let rt = unsafe { &mut *c.rt };
            if let Kind::Array(ad) = &mut rt.heap.get_mut(a).kind {
                ad.len += 1;
            }
        }
    }
}

/// Helper for `Op::RegExp(idx)`.
pub unsafe extern "C" fn jit_regexp(ctx: *mut JitCtx, pc: usize, idx: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    // Zero-sync fast path when `val_stack` has spare capacity.
    if c.val_len < c.val_cap {
        let rt = unsafe { &mut *c.rt };
        if let Some(code) = rt.frames.last().map(|fr| fr.code.clone()) {
            match rt.regexp_create_literal(&code, idx) {
                Ok(r) => {
                    unsafe { c.val_ptr.add(c.val_len).write(Value::Object(r)) };
                    c.val_len += 1;
                    c.objs_ptr = rt.heap.objects.as_mut_ptr();
                    c.objs_len = rt.heap.objects.len();
                    return 0;
                }
                Err(e) => {
                    if let Some(f) = rt.frames.last_mut() {
                        f.pc = pc + 1;
                    }
                    unsafe { c.sync_to_rt() };
                    unsafe { c.refresh_from_rt() };
                    c.exit_kind = EXIT_THROW;
                    c.thrown = Some(e);
                    return 1;
                }
            }
        }
    }
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let code = rt.frames.last().unwrap().code.clone();
        let r = rt.regexp_create_literal(&code, idx)?;
        rt.heap.val_stack.fpush(Value::Object(r));
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Escape-free fast path for `/lit/.flags`. Returns `0` on success (pushes flags string),
/// `2` to fall back without modifying the stack.
pub unsafe extern "C" fn jit_regexp_lit_flags(ctx: *mut JitCtx, idx: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    if c.val_len >= c.val_cap {
        return 2;
    }
    let rt = unsafe { &mut *c.rt };
    let Some(flags) = rt.regexp_lit_flags_cur(idx) else {
        return 2;
    };
    unsafe { c.val_ptr.add(c.val_len).write(Value::String(flags)) };
    c.val_len += 1;
    0
}

/// Escape-free, zero-allocation fast path for `/lit/.flags.length`. Returns `0` on success
/// (pushes length as `Value::Number`), `2` to fall back without modifying the stack.
pub unsafe extern "C" fn jit_regexp_lit_flags_len(ctx: *mut JitCtx, idx: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    if c.val_len >= c.val_cap {
        return 2;
    }
    let rt = unsafe { &mut *c.rt };
    let Some(len) = rt.regexp_lit_flags_len_cur(idx) else {
        return 2;
    };
    unsafe { c.val_ptr.add(c.val_len).write(Value::Number(len as f64)) };
    c.val_len += 1;
    0
}

/// Escape-free fast path for `/lit/.test(reg_str)`. Returns `0` on success (pushes bool),
/// `1` on thrown exception, `2` to fall back without modifying the stack.
pub unsafe extern "C" fn jit_regexp_lit_test(ctx: *mut JitCtx, pc: usize, idx: u32, s_slot: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    if c.val_len >= c.val_cap {
        return 2;
    }
    let s_ptr: *const JsStr = match unsafe { &*c.regs_ptr.add(s_slot as usize) } {
        Some(Value::String(s)) => s as *const JsStr,
        _ => return 2,
    };
    let rt = unsafe { &mut *c.rt };
    // SAFETY: `regexp_lit_test_cur` never mutates `reg_stack`, so `s_ptr` stays valid for the call.
    match rt.regexp_lit_test_cur(idx, unsafe { &*s_ptr }) {
        Some(Ok(b)) => {
            unsafe { c.val_ptr.add(c.val_len).write(Value::Bool(b)) };
            c.val_len += 1;
            0
        }
        Some(Err(e)) => {
            if let Some(f) = rt.frames.last_mut() {
                f.pc = pc + 4;
            }
            unsafe { c.sync_to_rt() };
            unsafe { c.refresh_from_rt() };
            c.exit_kind = EXIT_THROW;
            c.thrown = Some(e);
            1
        }
        None => 2,
    }
}

/// Escape-free fast path for `s.match(/lit/g)`. Replaces top-of-stack `s` with the match
/// result (`Array` or `null`). Returns `0` on success, `1` on throw, `2` to fall back.
pub unsafe extern "C" fn jit_str_match_regexp_lit(ctx: *mut JitCtx, pc: usize, idx: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    if c.val_len <= c.stack_base {
        return 2;
    }
    let top_ptr = unsafe { c.val_ptr.add(c.val_len - 1) };
    let s_ptr: *const JsStr = match unsafe { &*top_ptr } {
        Value::String(s) => s as *const JsStr,
        _ => return 2,
    };
    let rt = unsafe { &mut *c.rt };
    // SAFETY: `str_match_regexp_lit_cur` never mutates `val_stack`, so `s_ptr` stays valid for the call.
    match rt.str_match_regexp_lit_cur(idx, unsafe { &*s_ptr }) {
        Some(Ok(v)) => {
            unsafe {
                std::ptr::drop_in_place(top_ptr);
                top_ptr.write(v);
            }
            c.objs_ptr = rt.heap.objects.as_mut_ptr();
            c.objs_len = rt.heap.objects.len();
            0
        }
        Some(Err(e)) => {
            if let Some(f) = rt.frames.last_mut() {
                f.pc = pc + 3;
            }
            unsafe { c.sync_to_rt() };
            unsafe { c.refresh_from_rt() };
            c.exit_kind = EXIT_THROW;
            c.thrown = Some(e);
            1
        }
        None => 2,
    }
}

/// Zero-allocation fast path for `s.match(/<single-char>/g).length`. Replaces top-of-stack `s`
/// with `Value::Number(count)` when `count > 0`; returns `2` to fall back on `count == 0` or miss.
pub unsafe extern "C" fn jit_str_match_regexp_lit_len(ctx: *mut JitCtx, idx: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    if c.val_len <= c.stack_base {
        return 2;
    }
    let top_ptr = unsafe { c.val_ptr.add(c.val_len - 1) };
    let s_ptr: *const JsStr = match unsafe { &*top_ptr } {
        Value::String(s) => s as *const JsStr,
        _ => return 2,
    };
    let rt = unsafe { &mut *c.rt };
    match rt.str_match_regexp_lit_count_cur(idx, unsafe { &*s_ptr }) {
        Some(count) if count > 0 => {
            unsafe {
                std::ptr::drop_in_place(top_ptr);
                top_ptr.write(Value::Number(count as f64));
            }
            0
        }
        _ => 2,
    }
}

/// Zero-allocation fast path for `var m = s.match(/<single-char>/g); if (m) n += m.length;`
/// when `m` never escapes. Pops `s` from `val_stack`, counts matches, and adds `count` to
/// numeric `regs[n_slot]`. Returns `0` on success, `2` to fall back (leaving stack untouched).
pub unsafe extern "C" fn jit_str_match_regexp_lit_count_add(ctx: *mut JitCtx, idx: u32, n_slot: u32) -> u32 {
    let c = unsafe { &mut *ctx };
    if c.val_len <= c.stack_base || c.regs_ptr.is_null() {
        return 2;
    }
    let reg_ptr = unsafe { c.regs_ptr.add(n_slot as usize) };
    let cur_n = match unsafe { &*reg_ptr } {
        Some(Value::Number(v)) => *v,
        _ => return 2,
    };
    let top_ptr = unsafe { c.val_ptr.add(c.val_len - 1) };
    let s_ptr: *const JsStr = match unsafe { &*top_ptr } {
        Value::String(s) => s as *const JsStr,
        _ => return 2,
    };
    let rt = unsafe { &mut *c.rt };
    let Some(count) = rt.str_match_regexp_lit_count_cur(idx, unsafe { &*s_ptr }) else {
        return 2;
    };
    if count > 0 {
        unsafe {
            *reg_ptr = Some(Value::Number(cur_n + count as f64));
        }
    }
    c.val_len -= 1;
    unsafe {
        std::ptr::drop_in_place(top_ptr);
        rt.heap.val_stack.set_len(c.val_len);
    }
    0
}

/// Escape-free fast path for `s.replace(/lit/, const_str)`. Replaces top-of-stack `s` with
/// the replaced string. Returns `0` on success, `1` on throw, `2` to fall back.
pub unsafe extern "C" fn jit_str_replace_regexp_lit_str(
    ctx: *mut JitCtx,
    pc: usize,
    idx: u32,
    rep_ci: u32,
) -> u32 {
    let c = unsafe { &mut *ctx };
    if c.val_len <= c.stack_base {
        return 2;
    }
    let top_ptr = unsafe { c.val_ptr.add(c.val_len - 1) };
    let s_ptr: *const JsStr = match unsafe { &*top_ptr } {
        Value::String(s) => s as *const JsStr,
        _ => return 2,
    };
    let rep_ptr: *const JsStr = match unsafe { &*c.consts_ptr.add(rep_ci as usize) } {
        Value::String(r) => r as *const JsStr,
        _ => return 2,
    };
    let rt = unsafe { &mut *c.rt };
    // SAFETY: `str_replace_regexp_lit_str_cur` never mutates `val_stack` or `consts_ptr`.
    match rt.str_replace_regexp_lit_str_cur(idx, unsafe { &*s_ptr }, unsafe { &*rep_ptr }) {
        Some(Ok(out)) => {
            unsafe {
                std::ptr::drop_in_place(top_ptr);
                top_ptr.write(Value::String(out));
            }
            0
        }
        Some(Err(e)) => {
            if let Some(f) = rt.frames.last_mut() {
                f.pc = pc + 4;
            }
            unsafe { c.sync_to_rt() };
            unsafe { c.refresh_from_rt() };
            c.exit_kind = EXIT_THROW;
            c.thrown = Some(e);
            1
        }
        None => 2,
    }
}

/// Escape-free, zero-allocation fast path for `s.replace(/lit/, const_str).length`. Replaces
/// top-of-stack `s` with the resulting length as `Value::Number`. Returns `0` on success,
/// `1` on throw, `2` to fall back.
pub unsafe extern "C" fn jit_str_replace_regexp_lit_str_len(
    ctx: *mut JitCtx,
    pc: usize,
    idx: u32,
    rep_ci: u32,
) -> u32 {
    let c = unsafe { &mut *ctx };
    if c.val_len <= c.stack_base {
        return 2;
    }
    let top_ptr = unsafe { c.val_ptr.add(c.val_len - 1) };
    let s_ptr: *const JsStr = match unsafe { &*top_ptr } {
        Value::String(s) => s as *const JsStr,
        _ => return 2,
    };
    let rep_ptr: *const JsStr = match unsafe { &*c.consts_ptr.add(rep_ci as usize) } {
        Value::String(r) => r as *const JsStr,
        _ => return 2,
    };
    let rt = unsafe { &mut *c.rt };
    // SAFETY: `str_replace_regexp_lit_str_len_cur` never mutates `val_stack` or `consts_ptr`.
    match rt.str_replace_regexp_lit_str_len_cur(idx, unsafe { &*s_ptr }, unsafe { &*rep_ptr }) {
        Some(Ok(len)) => {
            unsafe {
                std::ptr::drop_in_place(top_ptr);
                top_ptr.write(Value::Number(len as f64));
            }
            0
        }
        Some(Err(e)) => {
            if let Some(f) = rt.frames.last_mut() {
                f.pc = pc + 5;
            }
            unsafe { c.sync_to_rt() };
            unsafe { c.refresh_from_rt() };
            c.exit_kind = EXIT_THROW;
            c.thrown = Some(e);
            1
        }
        None => 2,
    }
}

/// Escape-free fast path for `s.replace(/lit/, function(...) { ... })`. Replaces top-of-stack `s`
/// with the replaced string. Returns `0` on success, `1` on throw, `2` to fall back.
pub unsafe extern "C" fn jit_str_replace_regexp_lit_fn(
    ctx: *mut JitCtx,
    pc: usize,
    idx: u32,
    fn_idx: u32,
) -> u32 {
    let c = unsafe { &mut *ctx };
    if c.val_len <= c.stack_base {
        return 2;
    }
    let top_ptr = unsafe { c.val_ptr.add(c.val_len - 1) };
    let s_ptr: *const JsStr = match unsafe { &*top_ptr } {
        Value::String(s) => s as *const JsStr,
        _ => return 2,
    };
    let rt_mut = unsafe { &mut *c.rt };
    // SAFETY: `str_replace_regexp_lit_fn_pure_cur` never mutates `val_stack`.
    if let Some(out) = rt_mut.str_replace_regexp_lit_fn_pure_cur(idx, unsafe { &*s_ptr }, fn_idx) {
        unsafe {
            std::ptr::drop_in_place(top_ptr);
            top_ptr.write(Value::String(out));
        }
        return 0;
    }
    if !rt_mut.regexp_lit_protos_intact() {
        return 2;
    }
    let s = unsafe { (&*s_ptr).clone() };
    let rt = unsafe { c.sync_to_rt() };
    let Some((code, env)) = rt.frames.last().map(|fr| (fr.code.clone(), fr.env)) else {
        unsafe { c.refresh_from_rt() };
        return 2;
    };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 4;
    }
    match rt.str_replace_regexp_lit_fn(&code, idx, &s, fn_idx, env) {
        Some(Ok(out)) => {
            if let Some(slot) = rt.heap.val_stack.last_mut() {
                *slot = Value::String(out);
            }
            unsafe { c.refresh_from_rt() };
            0
        }
        Some(Err(e)) => {
            unsafe { c.refresh_from_rt() };
            c.exit_kind = EXIT_THROW;
            c.thrown = Some(e);
            1
        }
        None => {
            unsafe { c.refresh_from_rt() };
            2
        }
    }
}

/// Helper for `Op::TemplateObject(idx)`.
pub unsafe extern "C" fn jit_template_object(ctx: *mut JitCtx, idx: u32) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    let code = rt.frames.last().unwrap().code.clone();
    let key = (std::rc::Rc::as_ptr(&code) as usize, idx);
    let obj = if let Some(&o) = rt.template_cache.get(&key) {
        o
    } else {
        let (cooked, raw) = match code.templates.get(idx as usize) {
            Some(t) => (t.cooked.clone(), t.raw.clone()),
            None => (Vec::new(), Vec::new()),
        };
        let cooked: Vec<Value> = cooked
            .into_iter()
            .map(|x| x.map(Value::String).unwrap_or(Value::Undefined))
            .collect();
        let raw: Vec<Value> = raw.into_iter().map(Value::String).collect();
        let r = rt.new_array_from(raw);
        let t = rt.new_array_from(cooked);
        rt.raw_set(t, crate::value::PropKey::Atom(crate::interner::atoms::RAW), Value::Object(r), 0);
        let _ = rt.set_integrity(r, true);
        let _ = rt.set_integrity(t, true);
        rt.template_cache.insert(key, t);
        rt.template_keepalive.push(code);
        t
    };
    rt.heap.val_stack.fpush(Value::Object(obj));
    unsafe { c.refresh_from_rt() };
}

/// Helper for `Op::GetPrivate`: `[obj sym -> v]`.
pub unsafe extern "C" fn jit_get_private(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let s = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let o = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let v = if let (Value::Object(oi), Value::Symbol(sy)) = (&o, &s) {
            if let Some(p) = rt.heap.get(*oi).props.get(crate::value::PropKey::Sym(*sy)) {
                match &p.slot {
                    crate::heap::Slot::Data(v) => {
                        let v = v.clone();
                        rt.keep(&v);
                        v
                    }
                    crate::heap::Slot::Accessor { get: Some(g), .. } => {
                        let g = Value::Object(*g);
                        rt.call_value(&g, &Value::Object(*oi), &[])?
                    }
                    _ => return Err(rt.type_error("'#x' was defined without a getter")),
                }
            } else {
                return Err(rt.type_error("Cannot read private member from an object whose class did not declare it"));
            }
        } else {
            return Err(rt.type_error("Cannot read private member from an object whose class did not declare it"));
        };
        rt.heap.val_stack.fpush(v);
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::SetPrivate`: `[obj sym v -> v]`.
pub unsafe extern "C" fn jit_set_private(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let v = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let s = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let o = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        if let (Value::Object(oi), Value::Symbol(sy)) = (&o, &s) {
            let found = if let Some(p) = rt.heap.get_mut(*oi).props.get_mut(crate::value::PropKey::Sym(*sy)) {
                match &mut p.slot {
                    crate::heap::Slot::Data(slot) => {
                        if p.flags & crate::heap::W == 0 {
                            return Err(rt.type_error("Private method is not writable"));
                        }
                        *slot = v.clone();
                        Some(None)
                    }
                    crate::heap::Slot::Accessor { set: Some(st), .. } => Some(Some(*st)),
                    _ => return Err(rt.type_error("'#x' was defined without a setter")),
                }
            } else {
                None
            };
            match found {
                Some(None) => {}
                Some(Some(st)) => {
                    let st = Value::Object(st);
                    rt.call_value(&st, &Value::Object(*oi), &[v.clone()])?;
                }
                None => {
                    return Err(rt.type_error("Cannot write private member to an object whose class did not declare it"));
                }
            }
        } else {
            return Err(rt.type_error("Cannot write private member to an object whose class did not declare it"));
        }
        rt.heap.val_stack.fpush(v);
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::PrivateIn`: `[sym obj -> bool]`.
pub unsafe extern "C" fn jit_private_in(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        let o = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let s = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let r = match (&o, &s) {
            (Value::Object(o), Value::Symbol(s)) => rt.heap.get(*o).props.contains(crate::value::PropKey::Sym(*s)),
            _ => return Err(rt.type_error("Cannot use 'in' operator to search for a private field in a non-object")),
        };
        rt.heap.val_stack.fpush(Value::Bool(r));
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}

/// Helper for `Op::LoadNewTarget`.
pub unsafe extern "C" fn jit_load_new_target(ctx: *mut JitCtx) {
    let c = unsafe { &mut *ctx };
    let rt = unsafe { c.sync_to_rt() };
    let v = rt.frames.last().map(|f| f.new_target.clone()).unwrap_or(Value::Undefined);
    rt.heap.val_stack.fpush(v);
    unsafe { c.refresh_from_rt() };
}

/// Helper for `Op::NewSpread`: `[callee arr -> result]`.
pub unsafe extern "C" fn jit_new_spread(ctx: *mut JitCtx, pc: usize) -> u32 {
    let c = unsafe { &mut *ctx };
    let tbase = c.tbase;
    let rt = unsafe { c.sync_to_rt() };
    if rt.native_depth + 16 >= MAX_NATIVE_DEPTH {
        unsafe { c.refresh_from_rt() };
        c.exit_kind = EXIT_BAILOUT;
        c.exit_pc = pc;
        return 1;
    }
    if let Some(f) = rt.frames.last_mut() {
        f.pc = pc + 1;
    }
    let res = (|| -> Result<(), Value> {
        rt.jit_safepoint_inner(tbase)?;
        let arr = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        let args = rt.list_from_array_like(&arr)?;
        let callee = rt.heap.val_stack.pop().unwrap_or(Value::Undefined);
        if !rt.is_constructor(&callee) {
            let name = rt
                .frames
                .last()
                .and_then(|f| f.code.call_name(f.pc.saturating_sub(1)).map(str::to_owned));
            if let Some(n) = name {
                return Err(rt.type_error(&format!("{n} is not a constructor")));
            }
        }
        rt.native_depth += 1;
        let r = rt.construct_value(&callee, &args, Some(&callee));
        rt.native_depth -= 1;
        let v = r?;
        rt.heap.val_stack.fpush(v);
        Ok(())
    })();
    unsafe { finish_result(c, res) }
}
