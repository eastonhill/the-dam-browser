//! Mark-and-sweep collector.
//!
//! Roots: the global object and intrinsics, every VM frame (including frames
//! parked inside generators reachable from roots), host roots (`Runtime::root`),
//! the job queue and the temporary root stack that keeps values held in Rust
//! locals alive. Collection only starts at VM safe points (`Runtime::safepoint`)
//! or from `Runtime::gc`, never in the middle of an instruction.

use crate::fxhash::FxHashSet;
use crate::heap::*;
use crate::interp::{Frame, Job, Runtime, SuspendedFrame};
use crate::value::Value;

/// Mark worklist, L2-resident mark bitsets, and live-byte estimate.
struct Work {
    obj_stack: Vec<u32>,
    env_stack: Vec<u32>,
    obj_marks: Vec<u64>,
    env_marks: Vec<u64>,
    obj_limit: usize,
    env_limit: usize,
    bytes: usize,
    count_big_strings: bool,
    big_strings: FxHashSet<usize>,
    /// Marked WeakMaps, WeakSets and WeakRefs (indexes), for the ephemeron
    /// pass and for clearing dead entries without scanning the whole heap.
    weak: Vec<u32>,
    /// Slabs in `Heap::prop_slabs` referenced by at least one live object.
    live_prop_slabs: Vec<bool>,
}

impl Work {
    #[inline(always)]
    fn mark_obj(&mut self, id: u32) {
        let i = id as usize;
        if i >= self.obj_limit {
            return;
        }
        let w = i >> 6;
        let bit = 1u64 << (i & 63);
        // SAFETY: `i < self.obj_limit` and `obj_marks` has `ceil(obj_limit / 64)` words.
        let slot = unsafe { self.obj_marks.get_unchecked_mut(w) };
        if (*slot & bit) == 0 {
            *slot |= bit;
            self.obj_stack.push(id);
        }
    }

    #[inline(always)]
    fn mark_env(&mut self, id: u32) {
        let i = id as usize;
        if i >= self.env_limit {
            return;
        }
        let w = i >> 6;
        let bit = 1u64 << (i & 63);
        // SAFETY: `i < self.env_limit` and `env_marks` has `ceil(env_limit / 64)` words.
        let slot = unsafe { self.env_marks.get_unchecked_mut(w) };
        if (*slot & bit) == 0 {
            *slot |= bit;
            self.env_stack.push(id);
        }
    }

    #[inline(always)]
    fn is_obj_marked(&self, id: u32) -> bool {
        let i = id as usize;
        i < self.obj_limit && (self.obj_marks[i >> 6] & (1u64 << (i & 63))) != 0
    }
}

#[inline(always)]
fn val(v: &Value, work: &mut Work) {
    match v {
        Value::Object(o) => work.mark_obj(o.0),
        Value::String(s) => {
            if !work.count_big_strings {
                work.bytes += 16;
            } else {
                let len = s.len();
                if len < 256 {
                    // Small strings are mostly interned constants; a rough charge will do.
                    work.bytes += 16;
                } else if work.big_strings.insert(s.addr()) {
                    work.bytes += len * 2 + s.rope_nodes() * 96 + 48;
                }
            }
        }
        _ => {}
    }
}

#[inline(always)]
fn map_key_trace(k: &MapKey, work: &mut Work) {
    match k {
        MapKey::Object(o) => work.mark_obj(o.0),
        MapKey::String(s) => {
            if !work.count_big_strings {
                work.bytes += 16;
            } else {
                let len = s.len();
                if len < 256 {
                    work.bytes += 16;
                } else if work.big_strings.insert(s.addr()) {
                    work.bytes += len * 2 + s.rope_nodes() * 96 + 48;
                }
            }
        }
        _ => {}
    }
}

#[inline(always)]
fn trace_prop(p: &Prop, work: &mut Work) {
    match &p.slot {
        Slot::Data(v) => val(v, work),
        Slot::Accessor { get, set } => {
            if let Some(g) = get {
                work.mark_obj(g.0);
            }
            if let Some(s) = set {
                work.mark_obj(s.0);
            }
        }
    }
}

#[inline(always)]
fn trace_props(props: &PropMap, work: &mut Work) {
    match &props.dict {
        None => {
            if let Some(sid) = props.vals.slab_id() {
                if sid < work.live_prop_slabs.len() {
                    work.live_prop_slabs[sid] = true;
                }
            }
            for p in props.vals.as_slice() {
                trace_prop(p, work);
            }
        }
        Some(d) => {
            for entry in &d.entries {
                if let Some((_, p)) = entry {
                    trace_prop(p, work);
                }
            }
        }
    }
}

fn frame(f: &Frame, work: &mut Work) {
    work.mark_env(f.env.0);
    if let Some(o) = f.func {
        work.mark_obj(o.0);
    }
    if let Some(o) = f.gen_obj {
        work.mark_obj(o.0);
    }
    val(&f.this, work);
    val(&f.new_target, work);
    val(&f.ret, work);
}

fn suspended_frame(sf: &SuspendedFrame, work: &mut Work) {
    frame(&sf.frame, work);
    for v in &sf.stack {
        val(v, work);
    }
    for v in &sf.args {
        val(v, work);
    }
    for v in sf.regs.iter().flatten() {
        val(v, work);
    }
    for h in &sf.handlers {
        work.mark_env(h.env.0);
    }
}

fn reaction(r: &Reaction, work: &mut Work) {
    match &r.handler {
        Handler::Js(v) => val(v, work),
        Handler::Resume(g) => work.mark_obj(g.0),
        Handler::Native(_, v) => val(v, work),
    }
    if let Some(c) = &r.cap {
        val(&c.promise, work);
        val(&c.resolve, work);
        val(&c.reject, work);
    }
}

fn children(o: &Object, work: &mut Work) {
    work.bytes += 128 + o.props.len() * 56;
    if let Some(p) = o.proto {
        work.mark_obj(p.0);
    }
    if let Some(h) = &o.host {
        if let (Some(data), Some(trace)) = (&h.data, h.trace) {
            trace(data.as_ref(), &mut |v| val(v, work));
        }
    }
    trace_props(&o.props, work);
    match &o.kind {
        Kind::Ordinary => {}
        Kind::Array(a) => {
            work.bytes += a.elems.capacity() * 16;
            for v in a.elems.iter().flatten() {
                val(v, work);
            }
        }
        Kind::Closure(c) => {
            work.mark_env(c.env.0);
            if let Some(v) = &c.captured {
                val(v, work);
            }
            if let Some(ex) = &c.extra {
                if let Some(h) = ex.home {
                    work.mark_obj(h.0);
                }
                for f in &ex.fields {
                    if let Some(x) = f.func {
                        work.mark_obj(x.0);
                    }
                }
            }
        }
        Kind::Native(n) => {
            for v in &n.slots {
                val(v, work);
            }
        }
        Kind::Bound(b) => {
            work.mark_obj(b.target.0);
            val(&b.this, work);
            for v in &b.args {
                val(v, work);
            }
        }
        Kind::Map(m) | Kind::Set(m) => {
            work.bytes += m.entries.capacity() * 48;
            for e in &m.entries {
                if !e.key.is_empty() {
                    map_key_trace(&e.key, work);
                    val(&e.val, work);
                }
            }
        }
        // Weak collections hold object keys weakly; a WeakMap's value lives
        // while its key does (an ephemeron, marked in `collect`). Symbol keys
        // are not collected here, so they hold their values.
        Kind::WeakMap(m) => {
            work.bytes += m.entries.capacity() * 48;
            for e in &m.entries {
                if !e.key.is_empty() && !e.key.is_object() {
                    map_key_trace(&e.key, work);
                    val(&e.val, work);
                }
            }
        }
        Kind::WeakSet(m) => {
            work.bytes += m.entries.capacity() * 48;
            for e in &m.entries {
                if !e.key.is_empty() && !e.key.is_object() {
                    map_key_trace(&e.key, work);
                }
            }
        }
        // A WeakRef's target is not traced.
        Kind::WeakRef(_) => {}
        Kind::Promise(p) => {
            val(&p.value, work);
            for r in &p.reactions {
                reaction(r, work);
            }
        }
        Kind::Generator(g) => {
            if let Some(sf) = &g.frame {
                work.bytes += 256 + (sf.stack.capacity() + sf.args.capacity() + sf.regs.capacity()) * 16;
                suspended_frame(sf, work);
            }
            if let Some((_, v)) = &g.resume {
                val(v, work);
            }
            if let Some(p) = g.promise {
                work.mark_obj(p.0);
            }
            for r in &g.queue {
                val(&r.value, work);
                work.mark_obj(r.promise.0);
            }
        }
        Kind::IterRecord(r) => {
            val(&r.iter, work);
            val(&r.next, work);
            if let Some((a, _)) = r.array {
                work.mark_obj(a.0);
            }
        }
        Kind::ForIn(f) => work.mark_obj(f.obj.0),
        Kind::Iter(s) => match &**s {
            IterState::Array { obj, .. } => val(obj, work),
            IterState::Map { obj, .. } | IterState::Set { obj, .. } => work.mark_obj(obj.0),
            IterState::RegExp { re, .. } => val(re, work),
            IterState::Wrap { rec } => work.mark_obj(rec.0),
            IterState::String { .. } => {}
            IterState::Helper(h) => {
                work.mark_obj(h.rec.0);
                val(&h.f, work);
                for v in &h.buf {
                    val(v, work);
                }
                if let Some(i) = h.inner {
                    work.mark_obj(i.0);
                }
            }
        },
        Kind::ArrayBuffer(b) => {
            if !b.host_owned {
                work.bytes += b.bytes.capacity();
            }
        }
        Kind::TypedArray(t) | Kind::DataView(t) => work.mark_obj(t.buffer.0),
        Kind::Arguments(Some(m)) => work.mark_env(m.env.0),
        Kind::DisposeCapability(d) => {
            for r in &d.resources {
                val(&r.value, work);
                if let Some(m) = &r.method {
                    val(m, work);
                }
            }
            if let Some(e) = &d.error {
                val(e, work);
            }
        }
        Kind::Proxy(p) => {
            if let Some(t) = p.target {
                work.mark_obj(t.0);
            }
            if let Some(h) = p.handler {
                work.mark_obj(h.0);
            }
        }
        _ => {}
    }
}

/// Mark everything reachable from the work lists.
fn drain(heap: &Heap, work: &mut Work, live_objs: &mut usize, live_envs: &mut usize) {
    loop {
        while let Some(id) = work.obj_stack.pop() {
            let i = id as usize;
            let o = &heap.objects[i];
            if o.free {
                continue;
            }
            *live_objs += 1;
            // Fast inline paths for the two dominant heap kinds (`Closure` and `Ordinary`).
            match &o.kind {
                Kind::Closure(c) if o.props.dict.is_none() && o.props.vals.is_empty() && o.host.is_none() && c.extra.is_none() => {
                    work.bytes += 128;
                    if let Some(p) = o.proto {
                        work.mark_obj(p.0);
                    }
                    work.mark_env(c.env.0);
                    if let Some(v) = &c.captured {
                        val(v, work);
                    }
                }
                Kind::Ordinary if o.host.is_none() => {
                    work.bytes += 128 + o.props.len() * 56;
                    if let Some(p) = o.proto {
                        work.mark_obj(p.0);
                    }
                    trace_props(&o.props, work);
                }
                _ => {
                    if matches!(o.kind, Kind::WeakMap(_) | Kind::WeakSet(_) | Kind::WeakRef(_)) {
                        work.weak.push(id);
                    }
                    children(o, work);
                }
            }
        }
        let Some(id) = work.env_stack.pop() else {
            break;
        };
        let e = &heap.envs[id as usize];
        if e.free {
            continue;
        }
        *live_envs += 1;
        work.bytes += 64 + e.slots.capacity() * 16;
        if let Some(p) = e.parent {
            work.mark_env(p.0);
        }
        if let Some(o) = e.with_obj {
            work.mark_obj(o.0);
        }
        if let Some(ev) = &e.eval_vars {
            for (_, v) in ev.iter() {
                val(v, work);
            }
        }
        if e.inline_one {
            if let Some(v) = &e.inline {
                val(v, work);
            }
        } else {
            for v in e.slots.iter().flatten() {
                val(v, work);
            }
        }
    }
}

fn debug_gc() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SLOP_DEBUG_GC").is_some_and(|v| !v.is_empty() && v != "0"))
}

impl Runtime {
    /// Runs a full collection now.
    pub(crate) fn collect(&mut self) {
        let pending_before = self.pending_bytes();
        self.heap.allocated = 0;
        self.heap.bytes = 0;
        self.str_alloc_mark = crate::value::str_alloc_total();
        if !self.gc_enabled {
            return;
        }
        let dbg = debug_gc();
        let t0 = if dbg { Some(std::time::Instant::now()) } else { None };
        let objs_before = self.heap.objects.len();
        let envs_before = self.heap.envs.len();
        self.gc_count += 1;

        // Only dereference `JsStr` headers for big-string accounting when the
        // heap is under a tight memory limit or approaching it; on normal web
        // pages this avoids ~1M cold `Rc<StrInner>` cache misses per GC.
        let count_big_strings = self
            .memory_limit
            .is_some_and(|l| l <= (32 << 20) || self.live_bytes.saturating_add(pending_before) >= (l * 3) / 4);

        let mut obj_marks = vec![0u64; objs_before.div_ceil(64)];
        if !obj_marks.is_empty() {
            // Slot 0 is the permanent dummy object; keep its mark bit set.
            obj_marks[0] = 1;
        }
        let env_marks = vec![0u64; envs_before.div_ceil(64)];
        let mut work = Work {
            obj_stack: Vec::with_capacity(4096),
            env_stack: Vec::with_capacity(1024),
            obj_marks,
            env_marks,
            obj_limit: objs_before,
            env_limit: envs_before,
            bytes: 0,
            count_big_strings,
            big_strings: FxHashSet::default(),
            weak: Vec::new(),
            live_prop_slabs: vec![false; self.heap.prop_slabs.len()],
        };

        work.mark_obj(self.global.0);
        work.mark_env(self.global_env.0);
        self.intr.each(|o| work.mark_obj(o.0));
        for f in &self.frames {
            frame(f, &mut work);
        }
        for v in &self.heap.val_stack {
            val(v, &mut work);
        }
        for v in self.heap.reg_stack.iter().flatten() {
            val(v, &mut work);
        }
        for h in &self.heap.handler_stack {
            work.mark_env(h.env.0);
        }
        for o in &self.temp_roots {
            work.mark_obj(o.0);
        }
        for o in &self.kept_alive {
            work.mark_obj(o.0);
        }
        for v in self.roots.iter().flatten() {
            val(v, &mut work);
        }
        for (v, _) in self.global_lex.values() {
            if let Some(v) = v {
                val(v, &mut work);
            }
        }
        // The other realms (the current one's slot is an empty placeholder).
        for (i, r) in self.realms.iter().enumerate() {
            if i == self.realm as usize {
                continue;
            }
            work.mark_obj(r.global.0);
            if let Some(e) = r.global_env {
                work.mark_env(e.0);
            }
            r.intr.each(|o| work.mark_obj(o.0));
            for (v, _) in r.global_lex.values() {
                if let Some(v) = v {
                    val(v, &mut work);
                }
            }
        }
        for j in &self.jobs {
            match j {
                Job::Reaction { reaction: r, arg } => {
                    reaction(r, &mut work);
                    val(arg, &mut work);
                }
                Job::Thenable { promise, thenable, then } => {
                    work.mark_obj(promise.0);
                    val(thenable, &mut work);
                    val(then, &mut work);
                }
            }
        }
        work.mark_obj(self.cur_native.0);
        val(&self.new_target, &mut work);
        for o in self.template_cache.values() {
            work.mark_obj(o.0);
        }
        for o in &self.unhandled {
            work.mark_obj(o.0);
        }
        for w in &self.async_waits {
            work.mark_obj(w.promise.0);
        }
        self.module_roots(|env, v, o| {
            if let Some(e) = env {
                work.mark_env(e.0);
            }
            if let Some(v) = v {
                val(v, &mut work);
            }
            if let Some(o) = o {
                work.mark_obj(o.0);
            }
        });

        let min_threshold = self.gc_min_threshold;
        let heap = &mut self.heap;
        let mut live_objs = 0usize;
        let mut live_envs = 0usize;
        drain(heap, &mut work, &mut live_objs, &mut live_envs);

        // Ephemerons: a WeakMap value is reachable when its map and its key
        // are. Marking a value can make further keys reachable, so repeat
        // until nothing new is found.
        let is_live = |heap: &Heap, work: &Work, v: &Value| match v {
            Value::Object(o) => work.is_obj_marked(o.0) && !heap.objects[o.0 as usize].free,
            _ => true,
        };
        if !work.weak.is_empty() {
            // `work.weak` grows while this runs: a WeakMap found live through
            // another WeakMap's value (a cache of caches) is marked by
            // `drain` and must have its own entries looked at too, so the
            // list is read again each round.
            let mut weak_maps: Vec<u32> = Vec::new();
            let mut seen = 0usize;
            loop {
                weak_maps.extend(
                    work.weak[seen..].iter().copied().filter(|&i| matches!(heap.objects[i as usize].kind, Kind::WeakMap(_))),
                );
                seen = work.weak.len();
                for &w in &weak_maps {
                    let o = &heap.objects[w as usize];
                    if let Kind::WeakMap(m) = &o.kind {
                        for e in &m.entries {
                            if let MapKey::Object(ko) = e.key {
                                if work.is_obj_marked(ko.0) && !heap.objects[ko.0 as usize].free && !is_live(heap, &work, &e.val) {
                                    val(&e.val, &mut work);
                                }
                            }
                        }
                    }
                }
                // Only `drain` marks new weak maps, so with nothing left to
                // mark the list is complete too.
                if work.obj_stack.is_empty() && work.env_stack.is_empty() {
                    break;
                }
                drain(heap, &mut work, &mut live_objs, &mut live_envs);
            }
            // Forget what died: weak collection entries and WeakRef targets.
            for &w in &work.weak {
                let i = w as usize;
                let dead_keys: Vec<Value> = match &heap.objects[i].kind {
                    Kind::WeakMap(m) | Kind::WeakSet(m) => m
                        .entries
                        .iter()
                        .filter_map(|e| match e.key {
                            MapKey::Object(o) if !(work.is_obj_marked(o.0) && !heap.objects[o.0 as usize].free) => {
                                Some(Value::Object(o))
                            }
                            _ => None,
                        })
                        .collect(),
                    Kind::WeakRef(t) if !is_live(heap, &work, t) => vec![t.clone()],
                    _ => continue,
                };
                if dead_keys.is_empty() {
                    continue;
                }
                match &mut heap.objects[i].kind {
                    Kind::WeakMap(m) | Kind::WeakSet(m) => {
                        for k in &dead_keys {
                            m.delete(k);
                        }
                    }
                    Kind::WeakRef(t) => *t = Value::Undefined,
                    _ => {}
                }
            }
        }

        work.bytes += self.frames.len() * 128 + (heap.val_stack.len() + heap.reg_stack.len()) * 16;
        self.live_bytes = work.bytes + self.interner.bytes;
        // Clear the megamorphic property caches so dead shapes are not pinned.
        if !heap.mega_ic.is_empty() {
            for e in &mut heap.mega_ic {
                e.shape = 0;
                e.keep = None;
            }
        }
        if !heap.proto_mega_ic.is_empty() {
            for e in &mut heap.proto_mega_ic {
                e.epoch = 0;
                e.keep = None;
            }
        }
        heap.bump_proto_epoch();

        // Sweep: find the highest live object/env index BEFORE marking already-free
        // slots, so massive dead tails (e.g. after a 1M-closure burst) are truncated
        // in one bulk `Vec::truncate` without pushing/popping/retaining 1M free IDs.
        let t_mark = t0.map(|s| s.elapsed());
        let Work { mut obj_marks, mut env_marks, live_prop_slabs, .. } = work;
        let keep_objs = (live_objs + min_threshold.min(24_000)).max(4_096);
        let keep_envs = (live_envs + min_threshold.min(8_192)).max(2_048);

        let highest_live_obj = obj_marks
            .iter()
            .enumerate()
            .rev()
            .find_map(|(wi, &w)| if w != 0 { Some((wi << 6) + (63 - w.leading_zeros() as usize)) } else { None })
            .unwrap_or(0);
        let trunc_objs = (highest_live_obj + 1).max(keep_objs).min(objs_before);

        let highest_live_env = env_marks
            .iter()
            .enumerate()
            .rev()
            .find_map(|(wi, &w)| if w != 0 { Some((wi << 6) + (63 - w.leading_zeros() as usize)) } else { None })
            .unwrap_or(0);
        let trunc_envs = (highest_live_env + 1).max(keep_envs).min(envs_before);

        // Cursors of dead, unfinished Map/Set iterators, closed below so an
        // abandoned `m.keys()` does not pin a slot in its map.
        let mut dead_cursors = Vec::new();
        if trunc_objs < objs_before {
            // Check any dead tail objects for open Map/Set cursors and harvest
            // reusable small `PropMap`/`Array` buffers before bulk-truncating.
            for o in &mut heap.objects[trunc_objs..objs_before] {
                if !o.free {
                    match &mut o.kind {
                        Kind::Iter(s) => {
                            if let IterState::Map { obj, cursor, done: false, .. } | IterState::Set { obj, cursor, done: false, .. } = **s {
                                dead_cursors.push((obj, cursor));
                            }
                        }
                        Kind::Array(a) => {
                            let cap = a.elems.capacity();
                            if cap > 0 && cap <= 8 && heap.free_array_elems.len() < 24_000 {
                                a.elems.clear();
                                heap.free_array_elems.push(std::mem::take(&mut a.elems));
                            } else if (4096..=262_144).contains(&cap) {
                                crate::heap::recycle_large_array_elems(std::mem::take(&mut a.elems));
                            }
                        }
                        _ => {}
                    }
                    if heap.free_prop_vecs.len() < 24_000 {
                        if let Some(buf) = o.props.take_vals_buf() {
                            heap.free_prop_vecs.push(buf);
                        }
                    }
                }
            }
            heap.objects.truncate(trunc_objs);
            heap.free_objects.retain(|&i| (i as usize) < trunc_objs);
        }
        if trunc_envs < envs_before {
            heap.envs.truncate(trunc_envs);
            heap.free_envs.retain(|&i| (i as usize) < trunc_envs);
        }
        let sweep_objs = heap.objects.len();
        let sweep_envs = heap.envs.len();

        for &f in &heap.free_objects {
            let fi = f as usize;
            if fi < sweep_objs {
                obj_marks[fi >> 6] |= 1u64 << (fi & 63);
            }
        }
        for &f in &heap.free_envs {
            let fi = f as usize;
            if fi < sweep_envs {
                env_marks[fi >> 6] |= 1u64 << (fi & 63);
            }
        }
        let dead_est = sweep_objs.saturating_sub(live_objs + heap.free_objects.len());
        if dead_est > 0 {
            heap.free_objects.reserve(dead_est);
        }
        let obj_words = sweep_objs.div_ceil(64);
        for (wi, &mw) in obj_marks[..obj_words].iter().enumerate() {
            let mut dead = !mw;
            if dead == 0 {
                continue;
            }
            let base = wi << 6;
            while dead != 0 {
                let tz = dead.trailing_zeros() as usize;
                dead &= dead - 1;
                let i = base + tz;
                if i >= sweep_objs {
                    break;
                }
                let o = &mut heap.objects[i];
                if o.free {
                    continue;
                }
                if let Kind::Iter(s) = &o.kind {
                    if let IterState::Map { obj, cursor, done: false, .. } | IterState::Set { obj, cursor, done: false, .. } = **s {
                        dead_cursors.push((obj, cursor));
                    }
                } else if let Kind::Array(a) = &mut o.kind {
                    let cap = a.elems.capacity();
                    if cap > 0 && cap <= 8 && heap.free_array_elems.len() < 24_000 {
                        a.elems.clear();
                        heap.free_array_elems.push(std::mem::take(&mut a.elems));
                    } else if (4096..=262_144).contains(&cap) {
                        crate::heap::recycle_large_array_elems(std::mem::take(&mut a.elems));
                    }
                }
                o.proto = None;
                // Keep small `PropMap` buffers on a bounded nursery-sized hot pool
                // so short-lived object loops avoid per-cycle malloc/free while bursts
                // of dead objects still release their memory. Skip empty PropMaps fast.
                if o.props.shape.is_some() || o.props.dict.is_some() || o.props.vals.capacity() > 0 {
                    if heap.free_objects.len() < 24_000 {
                        o.props.reset_reuse();
                    } else {
                        if heap.free_prop_vecs.len() < 24_000 {
                            if let Some(buf) = o.props.take_vals_buf() {
                                heap.free_prop_vecs.push(buf);
                            }
                        }
                        o.props = crate::heap::PropMap::default();
                    }
                }
                o.kind = Kind::Ordinary;
                o.extensible = false;
                o.marked = false;
                o.free = true;
                o.has_host_hooks = false;
                o.is_proto = false;
                o.host = None;
                heap.free_objects.push(i as u32);
            }
        }
        for (obj, cursor) in dead_cursors {
            // A map that died too is already free or truncated (nothing is allocated mid-sweep).
            if (obj.0 as usize) < heap.objects.len() {
                if let Kind::Map(m) | Kind::Set(m) = &mut heap.objects[obj.0 as usize].kind {
                    m.close_cursor(cursor);
                }
            }
        }
        let env_words = sweep_envs.div_ceil(64);
        for (wi, &mw) in env_marks[..env_words].iter().enumerate() {
            let mut dead = !mw;
            if dead == 0 {
                continue;
            }
            let base = wi << 6;
            while dead != 0 {
                let tz = dead.trailing_zeros() as usize;
                dead &= dead - 1;
                let i = base + tz;
                if i >= sweep_envs {
                    break;
                }
                let e = &mut heap.envs[i];
                if e.free {
                    continue;
                }
                e.free = true;
                e.inline = None;
                e.inline_one = false;
                // Keep a small slot vector only on a bounded hot pool.
                if heap.free_envs.len() < 4_096 && e.slots.capacity() <= 16 {
                    e.slots.clear();
                } else {
                    e.slots = Vec::new();
                }
                e.parent = None;
                e.with_obj = None;
                e.eval_vars = None;
                heap.free_envs.push(i as u32);
            }
        }
        // Reclaim completely dead property slabs after all dead objects have dropped their `Prop`s.
        if !heap.prop_slabs.is_empty() {
            for (sid, slot) in heap.prop_slabs.iter_mut().enumerate() {
                if slot.is_some() && !live_prop_slabs.get(sid).copied().unwrap_or(false) {
                    if let Some(mut old) = slot.take() {
                        if heap.recycled_prop_slabs.len() < 16 {
                            old.used = 0;
                            heap.recycled_prop_slabs.push(old);
                        }
                    }
                    heap.free_prop_slabs.push(sid);
                }
            }
            if let Some(active) = heap.active_prop_slab {
                if heap.prop_slabs.get(active).and_then(|s| s.as_ref()).is_none() {
                    heap.active_prop_slab = None;
                }
            }
            while heap.prop_slabs.last().is_some_and(|s| s.is_none()) {
                heap.prop_slabs.pop();
            }
            let max_len = heap.prop_slabs.len();
            heap.free_prop_slabs.retain(|&id| id < max_len);
        }
        let live = live_objs + live_envs;
        let old_objs = objs_before;
        // Also trim bloated Vec tail capacity only when >66% of capacity is unused tail
        // after dead slots were truncated (avoids copying 100+ MB when still ~50% full).
        let obj_cap_target = heap.objects.len().max(keep_objs) + 65_536;
        if heap.objects.len() + 32_768 < old_objs
            && heap.objects.len() * 3 < heap.objects.capacity()
            && heap.objects.capacity() > obj_cap_target * 2
        {
            heap.objects.shrink_to(obj_cap_target);
        }
        if heap.free_objects.capacity() > heap.free_objects.len().max(1_024) * 2 {
            heap.free_objects.shrink_to(heap.free_objects.len().max(1_024));
        }

        let old_envs = envs_before;
        let env_cap_target = heap.envs.len().max(keep_envs) + 16_384;
        if heap.envs.len() + 16_384 < old_envs
            && heap.envs.len() * 3 < heap.envs.capacity()
            && heap.envs.capacity() > env_cap_target * 2
        {
            heap.envs.shrink_to(env_cap_target);
        }
        if heap.free_envs.capacity() > heap.free_envs.len().max(1_024) * 2 {
            heap.free_envs.shrink_to(heap.free_envs.len().max(1_024));
        }
        // A collection looks at every live cell, so the next one waits for a
        // share of the heap to be allocated before running again.
        let cells = heap.objects.len() + heap.envs.len();
        heap.threshold = if min_threshold == 0 { 0 } else { (live * 2).max(min_threshold).max(cells / 4) };
        if let Some(start) = t0 {
            let total_ms = start.elapsed().as_secs_f64() * 1000.0;
            let mark_ms = t_mark.unwrap_or_default().as_secs_f64() * 1000.0;
            eprintln!(
                "[gc #{}] total={total_ms:.1}ms (mark={mark_ms:.1}ms sweep={:.1}ms) objs={live_objs}/{objs_before}->{} (cap={}) envs={live_envs}/{envs_before}->{} live={:.1}MB interner={:.1}MB roots={} thresh={}",
                self.gc_count,
                total_ms - mark_ms,
                heap.objects.len(),
                heap.objects.capacity(),
                heap.envs.len(),
                self.live_bytes as f64 / (1024.0 * 1024.0),
                self.interner.bytes as f64 / (1024.0 * 1024.0),
                self.roots.len(),
                heap.threshold,
            );
        }
    }
}
