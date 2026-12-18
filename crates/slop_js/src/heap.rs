//! The object heap: objects, property maps, environments and the data behind
//! every built-in object kind. Objects are addressed by index (`ObjId`); the
//! collector lives in `gc`.

use crate::bytecode::FuncProto;
use crate::interp::{HandlerRec, Runtime, SuspendedFrame};
use crate::value::{JsStr, ObjId, PropKey, PropertyKey, Symbol, Value};
use std::any::Any;
use crate::fxhash::FxHashMap;
use std::collections::VecDeque;
use std::rc::Rc;

pub const W: u8 = 1;
pub const E: u8 = 2;
pub const C: u8 = 4;
pub const WEC: u8 = 7;
pub const WC: u8 = 5;

#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct EnvId(pub u32);

#[derive(Clone)]
#[repr(u8)]
pub enum Slot {
    Data(Value),
    Accessor { get: Option<ObjId>, set: Option<ObjId> },
}

#[derive(Clone)]
pub struct Prop {
    pub slot: Slot,
    pub flags: u8,
}

impl Prop {
    pub fn data(v: Value, flags: u8) -> Prop {
        Prop { slot: Slot::Data(v), flags }
    }
    pub fn writable(&self) -> bool {
        self.flags & W != 0
    }
    pub fn enumerable(&self) -> bool {
        self.flags & E != 0
    }
    pub fn configurable(&self) -> bool {
        self.flags & C != 0
    }
    /// True iff this property is a writable data slot (`Slot::Data(_)` with `W` set).
    #[inline(always)]
    pub fn is_writable_data(&self) -> bool {
        matches!(self.slot, Slot::Data(_)) && (self.flags & W) != 0
    }
}

/// A hidden class: the ordered list of property keys shared by every object
/// that got the same keys added in the same order. Objects in dictionary mode
/// get a private, key-less `Shape` that only serves as an identity token.
///
/// The interpreter's inline caches remember a shape's address together with
/// a slot number (and keep the shape alive, so the address is not reused);
/// an object whose `PropMap::token` matches has the cached key at that slot.
pub struct Shape {
    keys: Vec<PropKey>,
    /// True iff every shaped `PropMap` with this `Shape` holds ONLY writable
    /// data slots (`Slot::Data(_)` with `flags & W != 0`) across `0..keys.len()`.
    /// Defining/inserting any non-writable or accessor property transitions the
    /// object to a distinct `Shape` with `all_writable_data == false`, so a single
    /// `pmap_shape` pointer check in the JIT proves both `slot_tag == Data` and `W`.
    all_writable_data: bool,
    /// Cached twin `Shape` with the same `keys` and `all_writable_data == false`.
    non_plain: std::cell::RefCell<Option<std::rc::Weak<Shape>>>,
    /// Keeps the chain of shorter shapes (and so the transitions leading here)
    /// alive, so that the next object built the same way finds this shape again.
    _parent: Option<Rc<Shape>>,
    /// Key -> slot, built on first lookup for shapes with many keys.
    index: std::cell::OnceCell<FxHashMap<PropKey, u32>>,
    /// The first transition (most shapes only ever have one) ...
    first: std::cell::RefCell<Option<(PropKey, std::rc::Weak<Shape>)>>,
    /// ... and the others.
    transitions: std::cell::RefCell<FxHashMap<PropKey, std::rc::Weak<Shape>>>,
}

thread_local! {
    /// The shape of an object without properties (shared by all runtimes on the thread).
    static ROOT_SHAPE: Rc<Shape> = Rc::new(Shape::empty());
}

impl Shape {
    fn empty() -> Shape {
        Shape {
            keys: Vec::new(),
            all_writable_data: true,
            non_plain: Default::default(),
            _parent: None,
            index: std::cell::OnceCell::new(),
            first: Default::default(),
            transitions: Default::default(),
        }
    }
    fn new_child(self: &Rc<Shape>, k: PropKey) -> Rc<Shape> {
        let mut keys = Vec::with_capacity(self.keys.len() + 1);
        keys.extend_from_slice(&self.keys);
        keys.push(k);
        Rc::new(Shape {
            keys,
            all_writable_data: self.all_writable_data,
            non_plain: Default::default(),
            _parent: Some(self.clone()),
            index: std::cell::OnceCell::new(),
            first: Default::default(),
            transitions: Default::default(),
        })
    }
    /// Returns a `Shape` with the same `keys` and `all_writable_data == false`.
    pub(crate) fn non_plain(self: &Rc<Shape>) -> Rc<Shape> {
        if !self.all_writable_data {
            return self.clone();
        }
        let mut slot = self.non_plain.borrow_mut();
        if let Some(s) = slot.as_ref().and_then(|w| w.upgrade()) {
            return s;
        }
        let s = Rc::new(Shape {
            keys: self.keys.clone(),
            all_writable_data: false,
            non_plain: Default::default(),
            _parent: Some(self.clone()),
            index: std::cell::OnceCell::new(),
            first: Default::default(),
            transitions: Default::default(),
        });
        *slot = Some(Rc::downgrade(&s));
        s
    }
    /// Child shape after adding `k`, transitioning to non-plain if `!plain`.
    #[inline]
    fn child_for_prop(self: &Rc<Shape>, k: PropKey, plain: bool) -> Rc<Shape> {
        let next = self.child(k);
        if !plain && next.all_writable_data {
            next.non_plain()
        } else {
            next
        }
    }
    #[inline(always)]
    pub fn all_writable_data(&self) -> bool {
        self.all_writable_data
    }
    /// Slot of `k` (builds the hash index of a large shape).
    #[inline]
    fn find(&self, k: PropKey) -> Option<usize> {
        if self.keys.len() <= INDEX_MIN {
            return self.keys.iter().position(|x| *x == k);
        }
        let ix = self.index.get_or_init(|| self.keys.iter().enumerate().map(|(i, k)| (*k, i as u32)).collect());
        ix.get(&k).map(|&i| i as usize)
    }
    /// Slot of `k` without building an index: the existence check of an insert,
    /// which mostly runs on short-lived intermediate shapes.
    #[inline]
    fn find_no_index(&self, k: PropKey) -> Option<usize> {
        match self.index.get() {
            Some(ix) => ix.get(&k).map(|&i| i as usize),
            None => self.keys.iter().position(|x| *x == k),
        }
    }
    /// The shape after adding `k` (shared with every other object taking the same step).
    fn child(self: &Rc<Shape>, k: PropKey) -> Rc<Shape> {
        {
            let mut first = self.first.borrow_mut();
            match &*first {
                Some((fk, w)) if *fk == k => {
                    if let Some(s) = w.upgrade() {
                        return s;
                    }
                    let s = self.new_child(k);
                    *first = Some((k, Rc::downgrade(&s)));
                    return s;
                }
                Some((_, w)) if w.strong_count() > 0 => {}
                _ => {
                    let s = self.new_child(k);
                    *first = Some((k, Rc::downgrade(&s)));
                    return s;
                }
            }
        }
        let mut t = self.transitions.borrow_mut();
        if let Some(s) = t.get(&k).and_then(|w| w.upgrade()) {
            return s;
        }
        // Forget dead transitions now and then so the table stays proportional
        // to the live shapes.
        if t.len() >= 16 && t.len().is_power_of_two() {
            t.retain(|_, w| w.strong_count() > 0);
        }
        let s = self.new_child(k);
        t.insert(k, Rc::downgrade(&s));
        s
    }
    /// The shape reached from the empty one by adding `keys` in order.
    pub fn of(keys: &[PropKey]) -> Rc<Shape> {
        let mut s = ROOT_SHAPE.with(|r| r.clone());
        for k in keys {
            s = s.child(*k);
        }
        s
    }
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.keys.len()
    }
    #[inline(always)]
    pub fn keys(&self) -> &[PropKey] {
        &self.keys
    }
}

/// Bump-allocated slab chunk for shaped `PropMap` property arrays.
/// Eliminates per-object system `malloc`/`free` churn for shaped objects (`{ ... }`, `JSON.parse`).
/// Reclaimed by GC once no live object references the chunk, and dropped after `Heap::objects`.
const PROP_SLAB_CAP: usize = 4096;

pub(crate) struct PropSlab {
    buf: Box<[std::mem::MaybeUninit<Prop>]>,
    pub(crate) used: usize,
}

impl PropSlab {
    fn new() -> PropSlab {
        let mut v: Vec<std::mem::MaybeUninit<Prop>> = Vec::with_capacity(PROP_SLAB_CAP);
        // SAFETY: `MaybeUninit<Prop>` requires no initialization.
        unsafe { v.set_len(PROP_SLAB_CAP) };
        PropSlab { buf: v.into_boxed_slice(), used: 0 }
    }
}

/// Property value vector with fixed `(ptr, len, cap_tag)` layout (24 bytes, JIT-readable).
/// - `cap_tag & 1 == 0`: owns a heap `Vec<Prop>` buffer of capacity `cap_tag >> 1`.
/// - `cap_tag & 1 == 1`: borrows `cap = (cap_tag >> 1) & 0x7FFF` slots from `Heap::prop_slabs[cap_tag >> 16]`.
/// Live `Prop` elements in `0..len` are always dropped by `PropVec::drop`; slab backing memory is
/// reclaimed by `gc::collect` / `Drop for Heap`.
#[repr(C)]
pub struct PropVec {
    pub(crate) ptr: *mut Prop,
    pub(crate) len: usize,
    cap_tag: usize,
}

impl Default for PropVec {
    #[inline(always)]
    fn default() -> PropVec {
        PropVec::new()
    }
}

impl PropVec {
    #[inline(always)]
    pub const fn new() -> PropVec {
        PropVec { ptr: std::ptr::NonNull::dangling().as_ptr(), len: 0, cap_tag: 0 }
    }
    #[inline]
    pub fn from_vec(v: Vec<Prop>) -> PropVec {
        let mut v = std::mem::ManuallyDrop::new(v);
        PropVec { ptr: v.as_mut_ptr(), len: v.len(), cap_tag: v.capacity() << 1 }
    }
    #[inline(always)]
    pub(crate) unsafe fn from_slab(ptr: *mut Prop, len: usize, cap: usize, slab_id: usize) -> PropVec {
        debug_assert!(cap <= 0x7FFF);
        PropVec { ptr, len, cap_tag: (slab_id << 16) | (cap << 1) | 1 }
    }
    #[inline(always)]
    pub fn is_slab(&self) -> bool {
        (self.cap_tag & 1) != 0
    }
    #[inline(always)]
    pub fn slab_id(&self) -> Option<usize> {
        if (self.cap_tag & 1) != 0 {
            Some(self.cap_tag >> 16)
        } else {
            None
        }
    }
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.len
    }
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    #[inline(always)]
    pub fn capacity(&self) -> usize {
        if (self.cap_tag & 1) != 0 {
            (self.cap_tag >> 1) & 0x7FFF
        } else {
            self.cap_tag >> 1
        }
    }
    #[inline(always)]
    pub fn as_slice(&self) -> &[Prop] {
        if self.len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
        }
    }
    #[inline(always)]
    pub fn as_mut_slice(&mut self) -> &mut [Prop] {
        if self.len == 0 {
            &mut []
        } else {
            unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
        }
    }
    #[inline(always)]
    pub fn as_mut_ptr(&mut self) -> *mut Prop {
        self.ptr
    }
    #[inline(always)]
    pub unsafe fn set_len(&mut self, new_len: usize) {
        self.len = new_len;
    }
    #[inline(always)]
    pub fn get(&self, i: usize) -> Option<&Prop> {
        self.as_slice().get(i)
    }
    #[inline(always)]
    pub fn get_mut(&mut self, i: usize) -> Option<&mut Prop> {
        self.as_mut_slice().get_mut(i)
    }
    #[inline]
    pub fn clear(&mut self) {
        let len = self.len;
        if len > 0 {
            self.len = 0;
            unsafe {
                std::ptr::drop_in_place(std::ptr::slice_from_raw_parts_mut(self.ptr, len));
            }
        }
    }
    #[inline]
    fn grow_to(&mut self, new_cap: usize) {
        let mut nv: Vec<Prop> = Vec::with_capacity(new_cap);
        let len = self.len;
        if len > 0 {
            unsafe {
                std::ptr::copy_nonoverlapping(self.ptr, nv.as_mut_ptr(), len);
                nv.set_len(len);
            }
        }
        if !self.is_slab() {
            let old_cap = self.cap_tag >> 1;
            if old_cap > 0 {
                unsafe {
                    drop(Vec::<Prop>::from_raw_parts(self.ptr, 0, old_cap));
                }
            }
        }
        let mut nv = std::mem::ManuallyDrop::new(nv);
        self.ptr = nv.as_mut_ptr();
        self.len = len;
        self.cap_tag = nv.capacity() << 1;
    }
    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        let need = self.len + additional;
        let cap = self.capacity();
        if need <= cap {
            return;
        }
        let new_cap = need.max(cap.saturating_mul(2)).max(4);
        self.grow_to(new_cap);
    }
    #[inline]
    pub fn reserve_exact(&mut self, additional: usize) {
        let need = self.len + additional;
        if need <= self.capacity() {
            return;
        }
        self.grow_to(need);
    }
    #[inline]
    pub fn push(&mut self, p: Prop) {
        if self.len == self.capacity() {
            self.reserve(1);
        }
        unsafe {
            self.ptr.add(self.len).write(p);
        }
        self.len += 1;
    }
    /// Converts into an owned `Vec<Prop>`, detaching any heap allocation or copying out of a slab.
    pub fn into_vec(mut self) -> Vec<Prop> {
        let len = self.len;
        self.len = 0;
        if !self.is_slab() {
            let cap = self.cap_tag >> 1;
            self.cap_tag = 0;
            if cap == 0 {
                return Vec::new();
            }
            return unsafe { Vec::from_raw_parts(self.ptr, len, cap) };
        }
        self.cap_tag = 0;
        if len == 0 {
            return Vec::new();
        }
        let mut v = Vec::with_capacity(len);
        unsafe {
            std::ptr::copy_nonoverlapping(self.ptr, v.as_mut_ptr(), len);
            v.set_len(len);
        }
        v
    }
}

impl Drop for PropVec {
    #[inline]
    fn drop(&mut self) {
        let len = self.len;
        if len > 0 {
            self.len = 0;
            unsafe {
                std::ptr::drop_in_place(std::ptr::slice_from_raw_parts_mut(self.ptr, len));
            }
        }
        if !self.is_slab() {
            let cap = self.cap_tag >> 1;
            if cap > 0 {
                self.cap_tag = 0;
                unsafe {
                    drop(Vec::<Prop>::from_raw_parts(self.ptr, 0, cap));
                }
            }
        }
    }
}

/// Insertion-ordered property map. Small maps share their key list through
/// a [`Shape`] and keep only the values; maps that grow large or lose a
/// property switch to dictionary mode (linear up to 8 entries, hashed beyond).
pub struct PropMap {
    /// `None`: no properties yet (the root shape, created on demand).
    pub(crate) shape: Option<Rc<Shape>>,
    /// Shaped mode: values in key order.
    pub(crate) vals: PropVec,
    pub(crate) dict: Option<Box<Dict>>,
}

impl Default for PropMap {
    fn default() -> PropMap {
        PropMap { shape: None, vals: PropVec::new(), dict: None }
    }
}

#[derive(Default)]
pub(crate) struct Dict {
    pub(crate) entries: Vec<Option<(PropKey, Prop)>>,
    index: Option<FxHashMap<PropKey, u32>>,
    dead: usize,
    /// The map's `token()`: odd, from a counter, so it never equals a
    /// shape's address (or the empty layout's 1) and is never reused.
    pub(crate) token: usize,
}

thread_local! {
    static DICT_TOKEN: std::cell::Cell<usize> = const { std::cell::Cell::new(3) };
}

fn next_dict_token() -> usize {
    DICT_TOKEN.with(|t| {
        let v = t.get();
        t.set(v + 2);
        v
    })
}

const LINEAR_MAX: usize = 8;
/// Shapes with more keys get a hash index once they are looked up.
const INDEX_MIN: usize = 12;
/// Shaped maps with more keys switch to dictionary mode.
const SHAPED_MAX: usize = 32;

impl Dict {
    fn clone_fresh(&self) -> Dict {
        Dict {
            entries: self.entries.clone(),
            index: self.index.clone(),
            dead: self.dead,
            token: next_dict_token(),
        }
    }
    fn find(&self, k: PropKey) -> Option<usize> {
        match &self.index {
            Some(ix) => ix.get(&k).map(|&i| i as usize),
            None => self.entries.iter().position(|e| matches!(e, Some((key, _)) if *key == k)),
        }
    }
    /// Inserts a key known to be absent.
    fn push(&mut self, k: PropKey, p: Prop) {
        self.entries.push(Some((k, p)));
        let i = self.entries.len() - 1;
        match &mut self.index {
            Some(ix) => {
                ix.insert(k, i as u32);
            }
            None => {
                if self.entries.len() > LINEAR_MAX {
                    self.rebuild();
                }
            }
        }
    }
    fn rebuild(&mut self) {
        self.entries.retain(|e| e.is_some());
        self.dead = 0;
        if self.entries.len() > LINEAR_MAX {
            let mut ix = FxHashMap::with_capacity_and_hasher(self.entries.len() * 2, Default::default());
            for (i, e) in self.entries.iter().enumerate() {
                if let Some((k, _)) = e {
                    ix.insert(*k, i as u32);
                }
            }
            self.index = Some(ix);
        } else {
            self.index = None;
        }
    }
    fn remove_at(&mut self, i: usize, k: PropKey) -> Option<Prop> {
        let old = self.entries[i].take();
        if self.index.is_none() {
            self.entries.remove(i);
        } else {
            if let Some(ix) = &mut self.index {
                ix.remove(&k);
            }
            self.dead += 1;
            if self.dead > 16 && self.dead * 2 > self.entries.len() {
                self.rebuild();
            }
        }
        old.map(|e| e.1)
    }
}

impl PropMap {
    /// Identity of the current layout, for inline caches: equal tokens mean the
    /// same keys in the same slots. Never 0.
    #[inline]
    pub fn token(&self) -> usize {
        if let Some(d) = &self.dict {
            return d.token;
        }
        match &self.shape {
            Some(s) => Rc::as_ptr(s) as usize,
            None => 1,
        }
    }
    /// Fast shaped-mode token: `Rc::as_ptr(shape)` when shaped and non-empty, else 0.
    #[inline(always)]
    pub fn shaped_token(&self) -> usize {
        if self.dict.is_some() {
            return 0;
        }
        match &self.shape {
            Some(s) => Rc::as_ptr(s) as usize,
            None => 0,
        }
    }
    /// Direct slot access when the caller verified `shaped_token() != 0` (so `dict.is_none()`).
    #[inline(always)]
    pub fn shaped_slot(&self, i: usize) -> Option<&Prop> {
        self.vals.get(i)
    }
    /// Direct mutable slot access when the caller verified `shaped_token() != 0` (so `dict.is_none()`).
    #[inline(always)]
    pub fn shaped_slot_mut(&mut self, i: usize) -> Option<&mut Prop> {
        self.vals.get_mut(i)
    }
    /// The shape behind `token()` (`None` for the empty root layout).
    pub fn shape(&self) -> Option<&Rc<Shape>> {
        self.shape.as_ref()
    }
    /// Slot of `k`, for filling an inline cache.
    #[inline]
    pub fn slot_of(&self, k: PropKey) -> Option<usize> {
        self.find(k)
    }
    /// The property in slot `i` (valid while `token()` is unchanged).
    #[inline]
    pub fn slot(&self, i: usize) -> Option<&Prop> {
        match &self.dict {
            None => self.vals.get(i),
            Some(d) => d.entries.get(i).and_then(|e| e.as_ref()).map(|e| &e.1),
        }
    }
    #[inline]
    pub fn slot_mut(&mut self, i: usize) -> Option<&mut Prop> {
        match &mut self.dict {
            None => self.vals.get_mut(i),
            Some(d) => d.entries.get_mut(i).and_then(|e| e.as_mut()).map(|e| &mut e.1),
        }
    }
    #[inline]
    fn find(&self, k: PropKey) -> Option<usize> {
        match &self.dict {
            None => self.shape.as_ref()?.find(k),
            Some(d) => d.find(k),
        }
    }
    pub fn get(&self, k: PropKey) -> Option<&Prop> {
        let i = self.find(k)?;
        self.slot(i)
    }
    pub fn get_mut(&mut self, k: PropKey) -> Option<&mut Prop> {
        let i = self.find(k)?;
        self.slot_mut(i)
    }
    pub fn contains(&self, k: PropKey) -> bool {
        self.find(k).is_some()
    }
    /// A fresh identity token for a dictionary-mode map whose keys changed.
    fn new_token(&mut self) {
        if let Some(d) = &mut self.dict {
            d.token = next_dict_token();
        }
    }
    /// Moves the properties into a dictionary (with its own identity).
    fn to_dict(&mut self) {
        if self.dict.is_some() {
            return;
        }
        let mut d = Dict::default();
        if let Some(s) = &self.shape {
            for (k, p) in s.keys.iter().zip(std::mem::take(&mut self.vals).into_vec()) {
                d.push(*k, p);
            }
        }
        self.dict = Some(Box::new(d));
        // Dictionary maps have no shape; their identity is the dict token.
        self.shape = None;
        self.new_token();
    }
    /// Transitions a shaped map whose shape currently has `all_writable_data == true`
    /// to its distinct non-plain twin shape (invalidating JIT guards that assume
    /// all slots are writable data properties).
    #[inline]
    pub fn mark_non_plain(&mut self) {
        if self.dict.is_none() {
            if let Some(s) = &self.shape {
                if s.all_writable_data {
                    self.shape = Some(s.non_plain());
                }
            }
        }
    }
    /// A map with the properties of `shape` (which must have `vals.len()` keys).
    pub fn with_shape(shape: Rc<Shape>, vals: Vec<Prop>) -> PropMap {
        debug_assert_eq!(shape.keys.len(), vals.len());
        let shape = if shape.all_writable_data && !vals.iter().all(Prop::is_writable_data) {
            shape.non_plain()
        } else {
            shape
        };
        PropMap { shape: Some(shape), vals: PropVec::from_vec(vals), dict: None }
    }
    /// Populates an empty map with `shape` and the top `n` values popped from `val_stack`,
    /// reusing any recycled `vals` capacity.
    #[inline]
    pub fn init_shaped_pop(&mut self, shape: Rc<Shape>, val_stack: &mut Vec<Value>, n: usize) {
        debug_assert!(self.dict.is_none() && self.vals.is_empty());
        debug_assert_eq!(shape.keys.len(), n);
        let len = val_stack.len();
        let start = len - n;
        self.shape = Some(shape);
        if self.vals.capacity() < n {
            self.vals.reserve(n);
        }
        // SAFETY: `val_stack[start..len]` holds `n` initialized Values which are moved
        // directly into `self.vals`, and `val_stack` is shrunk via `set_len(start)` so
        // they are not double-dropped.
        unsafe {
            let src = val_stack.as_ptr().add(start);
            let dst = self.vals.as_mut_ptr();
            for i in 0..n {
                dst.add(i).write(Prop::data(src.add(i).read(), WEC));
            }
            self.vals.set_len(n);
            val_stack.set_len(start);
        }
    }
    /// Populates an empty map with a 2-key shape (e.g. closure `length`/`name`),
    /// reusing any recycled `vals` capacity.
    #[inline]
    pub fn init_shaped2(&mut self, shape: Rc<Shape>, p0: Prop, p1: Prop) {
        debug_assert!(self.dict.is_none() && self.vals.is_empty());
        let shape = if shape.all_writable_data && !(p0.is_writable_data() && p1.is_writable_data()) {
            shape.non_plain()
        } else {
            shape
        };
        self.shape = Some(shape);
        if self.vals.capacity() < 2 {
            self.vals.reserve(2);
        }
        self.vals.push(p0);
        self.vals.push(p1);
    }
    /// Populates an empty map with a 3-key shape (e.g. RegExp match `index`/`input`/`groups`),
    /// reusing any recycled `vals` capacity.
    #[inline]
    pub fn init_shaped3(&mut self, shape: Rc<Shape>, p0: Prop, p1: Prop, p2: Prop) {
        debug_assert!(self.dict.is_none() && self.vals.is_empty());
        let shape = if shape.all_writable_data && !(p0.is_writable_data() && p1.is_writable_data() && p2.is_writable_data()) {
            shape.non_plain()
        } else {
            shape
        };
        self.shape = Some(shape);
        if self.vals.capacity() < 3 {
            self.vals.reserve(3);
        }
        self.vals.push(p0);
        self.vals.push(p1);
        self.vals.push(p2);
    }
    /// Populates an empty map with `shape` and values moved from `src[base..]`, reusing recycled capacity.
    #[inline]
    pub fn init_shaped_values_from(&mut self, shape: Rc<Shape>, src: &mut Vec<Value>, base: usize) {
        debug_assert!(self.dict.is_none() && self.vals.is_empty());
        let n = src.len() - base;
        debug_assert_eq!(shape.len(), n);
        self.shape = Some(shape);
        if self.vals.capacity() < n {
            self.vals.reserve_exact(n);
        }
        unsafe {
            let sp = src.as_ptr().add(base);
            let dp = self.vals.as_mut_ptr();
            for i in 0..n {
                dp.add(i).write(Prop::data(sp.add(i).read(), WEC));
            }
            self.vals.set_len(n);
            src.set_len(base);
        }
    }
    /// Raw shaped `vals` slice when in shaped mode (`dict.is_none()`).
    #[inline(always)]
    pub fn shaped_vals(&self) -> Option<(&Rc<Shape>, &[Prop])> {
        if self.dict.is_none() {
            self.shape.as_ref().map(|s| (s, self.vals.as_slice()))
        } else {
            None
        }
    }
    /// Clears all properties while retaining a small heap `vals` allocation so
    /// recycled heap slots avoid repeated system malloc/free on short-lived objects.
    /// Slab-backed `vals` are always detached so GC can reclaim empty slabs.
    #[inline]
    pub fn reset_reuse(&mut self) {
        self.shape = None;
        self.dict = None;
        if self.vals.is_slab() || self.vals.capacity() > 16 {
            self.vals = PropVec::new();
        } else {
            self.vals.clear();
        }
    }
    /// Moves a retained empty heap `vals` buffer from a recycled slot into `self`.
    #[inline]
    pub fn take_capacity_from(&mut self, recycled: &mut PropMap) {
        if self.dict.is_none()
            && self.vals.is_empty()
            && self.vals.capacity() == 0
            && !recycled.vals.is_slab()
            && recycled.vals.capacity() != 0
        {
            debug_assert!(recycled.vals.is_empty());
            self.vals = std::mem::take(&mut recycled.vals);
        }
    }
    /// Detaches a heap `vals` buffer for pooling when a dead object is truncated.
    #[inline]
    pub fn take_vals_buf(&mut self) -> Option<Vec<Prop>> {
        if self.vals.is_slab() {
            return None;
        }
        let cap = self.vals.capacity();
        if cap > 0 && cap <= 16 {
            let mut v = std::mem::take(&mut self.vals).into_vec();
            v.clear();
            Some(v)
        } else {
            None
        }
    }
    /// Room for `n` properties, for an object about to get that many.
    pub fn reserve(&mut self, n: usize) {
        if self.dict.is_none() {
            let need = n.min(SHAPED_MAX);
            if self.vals.capacity() < need {
                self.vals.reserve(need - self.vals.len());
            }
        }
    }
    /// Pre-initializes an empty map directly in dictionary mode with capacity for `cap` entries
    /// (for built-in objects known to exceed `SHAPED_MAX`, avoiding 32 shape transitions + `to_dict`).
    pub fn init_dict(&mut self, cap: usize) {
        debug_assert!(self.dict.is_none() && self.vals.is_empty());
        let d = Dict {
            entries: Vec::with_capacity(cap),
            index: Some(FxHashMap::with_capacity_and_hasher(cap * 2, Default::default())),
            dead: 0,
            token: next_dict_token(),
        };
        self.dict = Some(Box::new(d));
        self.shape = None;
    }
    /// Whether a property can be appended by a known transition
    /// ([`PropMap::append_shaped`]).
    #[inline]
    pub fn can_append(&self) -> bool {
        self.dict.is_none() && self.vals.len() < SHAPED_MAX
    }
    /// Appends a property whose key takes this map's shape to `to`: what
    /// `insert` of that key would do, without looking the transition up.
    /// The caller knows the transition (it saw `insert` make it from a map
    /// with this `token()`) and has checked `can_append`.
    #[inline]
    pub fn append_shaped(&mut self, to: &Rc<Shape>, p: Prop) {
        let next = if to.all_writable_data && !p.is_writable_data() {
            to.non_plain()
        } else {
            to.clone()
        };
        self.shape = Some(next);
        self.vals.push(p);
    }
    pub fn insert(&mut self, k: PropKey, p: Prop) {
        let found = match &self.dict {
            None => self.shape.as_ref().and_then(|s| s.find_no_index(k)),
            Some(d) => d.find(k),
        };
        if let Some(i) = found {
            let non_plain = !p.is_writable_data();
            if let Some(slot) = self.slot_mut(i) {
                *slot = p;
            }
            if non_plain {
                self.mark_non_plain();
            }
            return;
        }
        if self.dict.is_none() && self.vals.len() >= SHAPED_MAX {
            self.to_dict();
        }
        match &mut self.dict {
            None => {
                let plain = p.is_writable_data();
                let next = match &self.shape {
                    Some(s) => s.child_for_prop(k, plain),
                    None => ROOT_SHAPE.with(|r| r.child_for_prop(k, plain)),
                };
                self.shape = Some(next);
                self.vals.push(p);
            }
            Some(d) => {
                d.push(k, p);
                self.new_token();
            }
        }
    }
    pub fn remove(&mut self, k: PropKey) -> Option<Prop> {
        self.find(k)?;
        self.to_dict();
        let d = self.dict.as_mut()?;
        let i = d.find(k)?;
        let old = d.remove_at(i, k);
        self.new_token();
        old
    }
    pub fn iter(&self) -> impl Iterator<Item = (PropKey, &Prop)> {
        let (keys, vals, entries): (&[PropKey], &[Prop], &[Option<(PropKey, Prop)>]) = match &self.dict {
            None => (self.shape.as_ref().map(|s| s.keys.as_slice()).unwrap_or(&[]), self.vals.as_slice(), &[]),
            Some(d) => (&[], &[], &d.entries),
        };
        keys.iter().copied().zip(vals.iter()).chain(entries.iter().filter_map(|e| e.as_ref().map(|(k, p)| (*k, p))))
    }
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (PropKey, &mut Prop)> {
        let (keys, vals, entries): (&[PropKey], &mut [Prop], &mut [Option<(PropKey, Prop)>]) = match &mut self.dict {
            None => (self.shape.as_ref().map(|s| s.keys.as_slice()).unwrap_or(&[]), self.vals.as_mut_slice(), &mut []),
            Some(d) => (&[], &mut [], &mut d.entries),
        };
        keys.iter().copied().zip(vals.iter_mut()).chain(entries.iter_mut().filter_map(|e| e.as_mut().map(|(k, p)| (*k, p))))
    }
    pub fn keys(&self) -> Vec<PropKey> {
        self.iter().map(|(k, _)| k).collect()
    }
    /// Puts the keys of `first` that the map has at its front, in that order;
    /// the others keep their order after them. (Gives the map a new identity.)
    pub fn move_to_front(&mut self, first: &[PropKey]) {
        self.to_dict();
        let Some(d) = self.dict.as_mut() else { return };
        let mut rest: Vec<Option<(PropKey, Prop)>> = std::mem::take(&mut d.entries).into_iter().filter(Option::is_some).collect();
        let pos: FxHashMap<PropKey, usize> = rest.iter().enumerate().map(|(i, e)| (e.as_ref().map(|e| e.0).unwrap(), i)).collect();
        let mut out = Vec::with_capacity(rest.len());
        for k in first {
            if let Some(&i) = pos.get(k) {
                if let Some(e) = rest[i].take() {
                    out.push(Some(e));
                }
            }
        }
        out.extend(rest.into_iter().filter(Option::is_some));
        d.entries = out;
        d.dead = 0;
        d.index = None;
        d.rebuild();
        self.new_token();
    }
    pub fn len(&self) -> usize {
        match &self.dict {
            None => self.vals.len(),
            Some(d) => d.entries.len() - d.dead,
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Property interception for host objects (`element.style`, `dataset`,
/// `localStorage`, indexed collections). Hooks see string and index keys only,
/// never symbols, and take precedence over the object's own properties;
/// returning `None`/`false` falls through to ordinary behaviour (including the
/// prototype chain).
pub trait HostHooks {
    /// `Ok(Some(v))`: the property exists with value `v`.
    fn get(&self, _rt: &mut Runtime, _this: &Value, _key: &PropertyKey) -> Result<Option<Value>, Value> {
        Ok(None)
    }
    /// `Ok(true)`: the assignment was handled.
    fn set(&self, _rt: &mut Runtime, _this: &Value, _key: &PropertyKey, _value: &Value) -> Result<bool, Value> {
        Ok(false)
    }
    /// `true` for objects whose `[[Set]]` unconditionally returns `false`
    /// (Module Namespace Exotic Objects, §10.4.6.9).
    fn reject_all_sets(&self) -> bool {
        false
    }
    /// `key in obj` / hasOwnProperty for intercepted keys.
    fn has(&self, _rt: &mut Runtime, _this: &Value, _key: &PropertyKey) -> bool {
        false
    }
    /// `Some(result)`: the deletion was handled.
    fn delete(&self, _rt: &mut Runtime, _this: &Value, _key: &PropertyKey) -> Option<bool> {
        None
    }
    /// Intercepted keys, listed before the object's own (for `Object.keys`, `for-in`).
    fn own_keys(&self, _rt: &mut Runtime, _this: &Value) -> Vec<PropertyKey> {
        Vec::new()
    }
    /// Whether intercepted properties report themselves as configurable
    /// (they are always writable and enumerable data properties).
    fn configurable(&self) -> bool {
        true
    }
}

pub struct HostData {
    pub data: Option<Rc<dyn Any>>,
    pub hooks: Option<Rc<dyn HostHooks>>,
    pub trace: Option<fn(&dyn Any, &mut dyn FnMut(&Value))>,
}

pub type NativeFnPtr = fn(&mut Runtime, &Value, &[Value]) -> Result<Value, Value>;
pub type NativeClosure = Rc<dyn Fn(&mut Runtime, Value, &[Value]) -> Result<Value, Value>>;

#[derive(Clone)]
pub enum NativeFn {
    Ptr(NativeFnPtr),
    Closure(NativeClosure),
}

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum Ctor {
    /// Not a constructor.
    None,
    /// Built-in constructor: allocates its own object, consults `new.target`.
    Builtin,
    /// Host constructor: `this` is a fresh object inheriting from `new.target.prototype`.
    Base,
}

#[derive(Clone)]
pub struct Native {
    pub f: NativeFn,
    pub ctor: Ctor,
    /// Captured values, traced by the collector.
    pub slots: Vec<Value>,
    /// 1 = Function.prototype.call, 2 = apply (the VM inlines these).
    pub special: u8,
    /// The realm the function belongs to (its [[Realm]]): calling it makes
    /// that realm current.
    pub realm: u16,
}

#[derive(Clone)]
pub struct FieldDef {
    pub key: PropKey,
    /// 0 field, 1 method, 2 getter, 3 setter.
    pub kind: u8,
    pub func: Option<ObjId>,
}

/// Rare closure metadata (class `super` home object and class field definitions),
/// boxed so normal/arrow closures stay compact and carry an inline captured value.
#[derive(Clone)]
pub struct ClosureExtra {
    pub home: Option<ObjId>,
    pub fields: Vec<FieldDef>,
}

pub struct Closure {
    pub proto: Rc<FuncProto>,
    pub env: EnvId,
    /// Inline immutable captured value (e.g. `for (let i = ...) () => i`), avoiding
    /// per-iteration `Env` allocation when the captured binding is never mutated.
    pub captured: Option<Value>,
    pub extra: Option<Box<ClosureExtra>>,
    /// `prototype` object not created yet (made on first access).
    pub lazy_proto: bool,
    /// `length` and `name` own properties not inserted into `props` yet.
    pub lazy_fn_props: bool,
    /// The realm the function was created in (its [[Realm]]).
    pub realm: u16,
}

impl Closure {
    #[inline]
    pub fn home(&self) -> Option<ObjId> {
        self.extra.as_ref().and_then(|e| e.home)
    }
    #[inline]
    pub fn set_home(&mut self, home: Option<ObjId>) {
        if home.is_none() && self.extra.is_none() {
            return;
        }
        self.extra.get_or_insert_with(|| Box::new(ClosureExtra { home: None, fields: Vec::new() })).home = home;
    }
    #[inline]
    pub fn fields(&self) -> &[FieldDef] {
        self.extra.as_ref().map(|e| e.fields.as_slice()).unwrap_or(&[])
    }
    #[inline]
    pub fn push_field(&mut self, f: FieldDef) {
        self.extra.get_or_insert_with(|| Box::new(ClosureExtra { home: None, fields: Vec::new() })).fields.push(f);
    }
}

#[derive(Clone)]
pub struct Bound {
    pub target: ObjId,
    pub this: Value,
    pub args: Vec<Value>,
}

#[derive(Clone)]
pub struct ArrayData {
    /// Dense elements [0, elems.len()); `None` is a hole.
    pub elems: Vec<Option<Value>>,
    pub len: u32,
    pub len_writable: bool,
    /// Number of index keys stored in the property map instead.
    pub sparse: u32,
}

const CTRL_EMPTY: u8 = 0x00;
const CTRL_DELETED: u8 = 0x01;
const GROUP_WIDTH: usize = 16;

/// 16-byte SwissTable control group loaded once into an XMM register (on x86_64)
/// so tag matching, empty detection, and empty-or-deleted scanning share a single load.
#[derive(Copy, Clone)]
struct CtrlGroup {
    #[cfg(target_arch = "x86_64")]
    v: std::arch::x86_64::__m128i,
    #[cfg(not(target_arch = "x86_64"))]
    v: [u8; GROUP_WIDTH],
}

impl CtrlGroup {
    #[inline(always)]
    fn load(ctrl: &[u8], pos: usize) -> Self {
        debug_assert!(pos + GROUP_WIDTH <= ctrl.len());
        #[cfg(target_arch = "x86_64")]
        {
            use std::arch::x86_64::{__m128i, _mm_loadu_si128};
            // SAFETY: x86_64 guarantees SSE2 and `pos + 16 <= ctrl.len()`.
            Self { v: unsafe { _mm_loadu_si128(ctrl.as_ptr().add(pos) as *const __m128i) } }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let mut v = [0u8; GROUP_WIDTH];
            // SAFETY: `pos + 16 <= ctrl.len()`.
            unsafe {
                std::ptr::copy_nonoverlapping(ctrl.as_ptr().add(pos), v.as_mut_ptr(), GROUP_WIDTH);
            }
            Self { v }
        }
    }

    #[inline(always)]
    fn match_byte(self, byte: u8) -> u16 {
        #[cfg(target_arch = "x86_64")]
        {
            use std::arch::x86_64::{_mm_cmpeq_epi8, _mm_movemask_epi8, _mm_set1_epi8};
            unsafe { _mm_movemask_epi8(_mm_cmpeq_epi8(self.v, _mm_set1_epi8(byte as i8))) as u16 }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let mut mask = 0u16;
            let mut k = 0usize;
            while k < GROUP_WIDTH {
                if self.v[k] == byte {
                    mask |= 1u16 << k;
                }
                k += 1;
            }
            mask
        }
    }

    #[inline(always)]
    fn match_empty(self) -> u16 {
        #[cfg(target_arch = "x86_64")]
        {
            use std::arch::x86_64::{_mm_cmpeq_epi8, _mm_movemask_epi8, _mm_setzero_si128};
            unsafe { _mm_movemask_epi8(_mm_cmpeq_epi8(self.v, _mm_setzero_si128())) as u16 }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            self.match_byte(CTRL_EMPTY)
        }
    }

    #[inline(always)]
    fn match_empty_or_deleted(self) -> u16 {
        #[cfg(target_arch = "x86_64")]
        {
            use std::arch::x86_64::_mm_movemask_epi8;
            unsafe { (!_mm_movemask_epi8(self.v)) as u16 }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let mut mask = 0u16;
            let mut k = 0usize;
            while k < GROUP_WIDTH {
                if self.v[k] < 0x80 {
                    mask |= 1u16 << k;
                }
                k += 1;
            }
            mask
        }
    }
}

/// Returns a 16-bit bitmask where bit `k` is set iff `ctrl[pos + k] == byte`.
/// Requires `pos + GROUP_WIDTH <= ctrl.len()` (guaranteed by the 16-byte mirrored tail).
#[inline(always)]
fn match_byte(ctrl: &[u8], pos: usize, byte: u8) -> u16 {
    CtrlGroup::load(ctrl, pos).match_byte(byte)
}

/// Returns a 16-bit bitmask where bit `k` is set iff `ctrl[pos + k]` is `CTRL_EMPTY` or
/// `CTRL_DELETED` (both have MSB = 0, whereas occupied tags have MSB = 1).
#[inline(always)]
fn match_empty_or_deleted(ctrl: &[u8], pos: usize) -> u16 {
    CtrlGroup::load(ctrl, pos).match_empty_or_deleted()
}
/// Upper bound (exclusive) for the L1-resident small non-negative integer key bitset (16 KiB max)
/// and direct-indexed `int_slots` table.
pub(crate) const INT_BITS_MAX: usize = 131_072;
const INT_SLOTS_MAX: usize = INT_BITS_MAX;
/// Maximum jump above current `int_slots.len()` that triggers dense growth (avoids allocating
/// 512 KiB for a sparse set like `new Set([100000])`).
const INT_SLOTS_GROW_WINDOW: usize = 4096;

#[inline(always)]
fn h2_tag(h: u64) -> u8 {
    0x80 | ((h >> 57) as u8)
}

#[inline(always)]
fn small_int_key(v: &Value) -> Option<usize> {
    if let Value::Number(n) = *v {
        if n >= 0.0 && n < INT_BITS_MAX as f64 {
            let i = n as usize;
            if i as f64 == n {
                return Some(i);
            }
        }
    }
    None
}

#[inline(always)]
fn hash_f64_bits(bits: u64) -> (u64, u8) {
    const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;
    let mut h = (bits ^ 0x9e37_79b9_7f4a_7c15).wrapping_mul(SEED);
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    (h, h2_tag(h))
}

#[inline(always)]
fn hash_int_u32(n: u32) -> (u64, u8) {
    hash_f64_bits((n as f64).to_bits())
}

/// Fast SameValueZero hash of a `Value`: returns `(hash64, h2_ctrl)`.
#[inline]
fn map_hash_value(v: &Value) -> (u64, u8) {
    const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;
    let mut h: u64 = match v {
        Value::Undefined => 1u64.wrapping_mul(SEED),
        Value::Null => 2u64.wrapping_mul(SEED),
        Value::Bool(b) => (3u64 + *b as u64).wrapping_mul(SEED),
        Value::Number(n) => {
            let bits = if *n == 0.0 {
                0.0f64.to_bits()
            } else if n.is_nan() {
                f64::NAN.to_bits()
            } else {
                n.to_bits()
            };
            return hash_f64_bits(bits);
        }
        Value::String(s) => {
            let h = s.fast_hash();
            return (h, h2_tag(h));
        }
        Value::Symbol(s) => ((s.0 as u64) | (5u64 << 32)).wrapping_mul(SEED),
        Value::Object(o) => ((o.0 as u64) | (6u64 << 32)).wrapping_mul(SEED),
        Value::BigInt(b) => {
            use std::hash::BuildHasher;
            crate::fxhash::FxBuildHasher::default().hash_one(b)
        }
    };
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    (h, h2_tag(h))
}

/// Compact 16-byte key stored in `MapData::entries` (paired with 16-byte `Value` = 32-byte
/// `MapEntry`, half a 64-byte cache line with zero cache-line straddling).
/// Short Latin-1 strings (`0..=7` code units) are packed into `ShortAscii(u64)`, and small
/// non-negative integers (`0..INT_SLOTS_MAX`) are stored as `Int(u32)`.
#[repr(u8)]
#[derive(Clone)]
pub enum MapKey {
    Empty,
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    String(JsStr),
    Symbol(Symbol),
    Object(ObjId),
    BigInt(Rc<crate::bigint::BigInt>),
    /// Byte 0 = length (`0..=7`), bytes `1..=len` = Latin-1 code units, upper bytes = `0`.
    ShortAscii(u64),
    /// Non-negative small integer (`0..INT_SLOTS_MAX`), `-0.0` canonicalized to `0`.
    Int(u32),
    /// Packed short Latin-1 prefix (`1..=3` bytes) + `u32` decimal suffix (`bits 0..32 = idx`,
    /// `bits 32..64 = prefix_tag`). Only lives in `prefix_slots`-indexed entries.
    PrefixU32(u64),
}

/// 32-byte entry in `MapData::entries` (`key == MapKey::Empty` marks a deleted tombstone).
#[derive(Clone)]
pub struct MapEntry {
    pub key: MapKey,
    pub val: Value,
}

impl MapKey {
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        matches!(self, MapKey::Empty)
    }

    #[inline(always)]
    pub fn is_object(&self) -> bool {
        matches!(self, MapKey::Object(_))
    }

    /// Converts a general `Value` into a `MapKey`, normalizing `-0.0` to `+0.0`.
    #[inline]
    pub fn from_value(v: Value) -> MapKey {
        match v {
            Value::Undefined => MapKey::Undefined,
            Value::Null => MapKey::Null,
            Value::Bool(b) => MapKey::Bool(b),
            Value::Number(n) => MapKey::Number(if n == 0.0 { 0.0 } else { n }),
            Value::String(s) => MapKey::String(s),
            Value::Symbol(s) => MapKey::Symbol(s),
            Value::Object(o) => MapKey::Object(o),
            Value::BigInt(b) => MapKey::BigInt(b),
        }
    }

    /// Materializes a `Value` for JS iteration (`keys()`, `entries()`, `forEach()`).
    #[inline]
    pub fn to_value(&self) -> Value {
        match self {
            MapKey::Empty | MapKey::Undefined => Value::Undefined,
            MapKey::Null => Value::Null,
            MapKey::Bool(b) => Value::Bool(*b),
            MapKey::Number(n) => Value::Number(*n),
            MapKey::String(s) => Value::String(s.clone()),
            MapKey::Symbol(s) => Value::Symbol(*s),
            MapKey::Object(o) => Value::Object(*o),
            MapKey::BigInt(b) => Value::BigInt(b.clone()),
            MapKey::ShortAscii(packed) => Value::String(unpack_short_latin1(*packed)),
            MapKey::Int(i) => Value::Number(*i as f64),
            MapKey::PrefixU32(p) => Value::String(unpack_short_latin1(pack_short_prefix_u32(*p))),
        }
    }

    /// SameValueZero equality against a `Value` (ECMA-262 §7.2.11).
    #[inline]
    pub fn eq_value(&self, v: &Value) -> bool {
        match (self, v) {
            (MapKey::String(x), Value::String(y)) => x == y,
            (MapKey::ShortAscii(p), Value::String(y)) => pack_short_latin1_u16(y.as_slice()) == Some(*p),
            (MapKey::PrefixU32(p), Value::String(y)) => {
                pack_short_latin1_u16(y.as_slice()) == Some(pack_short_prefix_u32(*p))
            }
            (MapKey::Number(x), Value::Number(y)) => x == y || (x.is_nan() && y.is_nan()),
            (MapKey::Int(x), Value::Number(y)) => (*x as f64) == *y,
            (MapKey::Object(x), Value::Object(y)) => x == y,
            (MapKey::Symbol(x), Value::Symbol(y)) => x == y,
            (MapKey::Bool(x), Value::Bool(y)) => x == y,
            (MapKey::Undefined, Value::Undefined) | (MapKey::Null, Value::Null) => true,
            (MapKey::BigInt(x), Value::BigInt(y)) => x == y,
            _ => false,
        }
    }
}

const MAP_DEC2: &[u8; 200] = b"\
0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";

/// Little-endian 2-byte ASCII decimal pairs (`00`..`99`) for register-only `pack_short_prefix_u32`.
const MAP_DEC2_U16: [u16; 100] = {
    let mut t = [0u16; 100];
    let mut i = 0;
    while i < 100 {
        t[i] = ((b'0' + (i / 10) as u8) as u16) | (((b'0' + (i % 10) as u8) as u16) << 8);
        i += 1;
    }
    t
};

#[inline(always)]
fn pack_short_latin1_u16(units: &[u16]) -> Option<u64> {
    let len = units.len();
    if len > 7 {
        return None;
    }
    let mut bytes = [0u8; 8];
    bytes[0] = len as u8;
    let mut i = 0;
    while i < len {
        // SAFETY: `i < len == units.len()`.
        let u = unsafe { *units.get_unchecked(i) };
        if u > 0xFF {
            return None;
        }
        bytes[1 + i] = u as u8;
        i += 1;
    }
    Some(u64::from_le_bytes(bytes))
}

#[inline(always)]
fn pack_prefix_u32(prefix: &[u16], mut n: u32) -> Option<u64> {
    let plen = prefix.len();
    let dlen = if n < 10_000 {
        if n < 100 {
            if n < 10 { 1 } else { 2 }
        } else if n < 1_000 {
            3
        } else {
            4
        }
    } else if n < 100_000 {
        5
    } else if n < 1_000_000 {
        6
    } else if n < 10_000_000 {
        7
    } else {
        return None;
    };
    let total = plen + dlen;
    if total > 7 {
        return None;
    }
    let mut bytes = [0u8; 8];
    bytes[0] = total as u8;
    let mut i = 0;
    while i < plen {
        // SAFETY: `i < plen == prefix.len()` and `1 + i < 8`.
        let u = unsafe { *prefix.get_unchecked(i) };
        if u > 0xFF {
            return None;
        }
        unsafe { *bytes.get_unchecked_mut(1 + i) = u as u8 };
        i += 1;
    }
    let mut pos = 1 + total;
    while n >= 100 {
        let d = ((n % 100) as usize) * 2;
        n /= 100;
        pos -= 2;
        // SAFETY: `1 + plen <= pos` and `pos + 1 < 8`; `d + 1 < 200`.
        unsafe {
            *bytes.get_unchecked_mut(pos) = *MAP_DEC2.get_unchecked(d);
            *bytes.get_unchecked_mut(pos + 1) = *MAP_DEC2.get_unchecked(d + 1);
        }
    }
    if n >= 10 {
        let d = (n as usize) * 2;
        pos -= 2;
        // SAFETY: `1 + plen <= pos` and `pos + 1 < 8`; `d + 1 < 200`.
        unsafe {
            *bytes.get_unchecked_mut(pos) = *MAP_DEC2.get_unchecked(d);
            *bytes.get_unchecked_mut(pos + 1) = *MAP_DEC2.get_unchecked(d + 1);
        }
    } else {
        // SAFETY: `1 + plen <= pos - 1 < 8`.
        unsafe { *bytes.get_unchecked_mut(pos - 1) = b'0' + n as u8 };
    }
    Some(u64::from_le_bytes(bytes))
}

/// Directly packs a compile-time-verified short Latin-1 prefix (`1..=3` bytes) + `u32` key
/// (already bounded so `plen + dlen <= 7`) into a `MapKey::ShortAscii` `u64` without touching
/// `consts_ptr`, `JsStr`, or any fallback buffer.
/// Layout of `packed_prefix_and_key`:
/// - bits `0..32`: `key_u32`
/// - bits `32..40`: `prefix[0]`
/// - bits `40..48`: `prefix[1]` (0 if `plen < 2`)
/// - bits `48..56`: `prefix[2]` (0 if `plen < 3`)
/// - bits `56..64`: `plen` (`1..=3`)
#[inline(always)]
pub(crate) fn pack_short_prefix_u32(packed_prefix_and_key: u64) -> u64 {
    let plen = (packed_prefix_and_key >> 56) as u32;
    let n = packed_prefix_and_key as u32;
    let (digits_le, dlen): (u64, u32) = if n < 10_000 {
        if n < 100 {
            if n < 10 {
                ((b'0' as u64) + (n as u64), 1)
            } else {
                // SAFETY: `n < 100`.
                (unsafe { *MAP_DEC2_U16.get_unchecked(n as usize) } as u64, 2)
            }
        } else if n < 1_000 {
            let q = n / 100;
            let r = (n - q * 100) as usize;
            // SAFETY: `r < 100`.
            let d = ((b'0' as u64) + (q as u64)) | ((unsafe { *MAP_DEC2_U16.get_unchecked(r) } as u64) << 8);
            (d, 3)
        } else {
            let q = (n / 100) as usize;
            let r = (n as usize) - q * 100;
            // SAFETY: `q < 100 && r < 100`.
            let d = (unsafe { *MAP_DEC2_U16.get_unchecked(q) } as u64)
                | ((unsafe { *MAP_DEC2_U16.get_unchecked(r) } as u64) << 16);
            (d, 4)
        }
    } else if n < 100_000 {
        let q1 = n / 10_000;
        let rem = n - q1 * 10_000;
        let q2 = (rem / 100) as usize;
        let r2 = (rem as usize) - q2 * 100;
        // SAFETY: `q2 < 100 && r2 < 100`.
        let d = ((b'0' as u64) + (q1 as u64))
            | ((unsafe { *MAP_DEC2_U16.get_unchecked(q2) } as u64) << 8)
            | ((unsafe { *MAP_DEC2_U16.get_unchecked(r2) } as u64) << 24);
        (d, 5)
    } else {
        let q1 = (n / 10_000) as usize;
        let rem = n - (q1 as u32) * 10_000;
        let q2 = (rem / 100) as usize;
        let r2 = (rem as usize) - q2 * 100;
        // SAFETY: `n < 1_000_000` (guaranteed by caller) => `q1 < 100 && q2 < 100 && r2 < 100`.
        let d = (unsafe { *MAP_DEC2_U16.get_unchecked(q1) } as u64)
            | ((unsafe { *MAP_DEC2_U16.get_unchecked(q2) } as u64) << 16)
            | ((unsafe { *MAP_DEC2_U16.get_unchecked(r2) } as u64) << 32);
        (d, 6)
    };
    let total = plen + dlen;
    debug_assert!(plen >= 1 && plen <= 3 && total <= 7);
    let prefix_bits = ((packed_prefix_and_key >> 32) & 0x00FF_FFFF) << 8;
    (total as u64) | prefix_bits | (digits_le << ((1 + plen) * 8))
}

/// Exclusive upper bound for `MapData::prefix_slots` so every indexed key fits in `MapKey::ShortAscii` (`plen + dlen <= 7`).
#[inline(always)]
fn prefix_slots_max(prefix_tag: u32) -> usize {
    match prefix_tag >> 24 {
        1 => INT_SLOTS_MAX,
        2 => 100_000,
        3 => 10_000,
        _ => 0,
    }
}

/// Exact inverse of `pack_short_prefix_u32`: returns `Some(idx)` iff `packed` is a `ShortAscii`
/// string equal to `<prefix_tag><canonical decimal idx>` (no leading zeros except `"0"`).
#[inline(always)]
fn match_prefix_packed(prefix_tag: u32, packed: u64) -> Option<usize> {
    let plen = (prefix_tag >> 24) as usize;
    let total = (packed & 0xFF) as usize;
    if total <= plen || plen == 0 || plen > 3 {
        return None;
    }
    let pmask = (1u64 << (plen * 8)) - 1;
    let pbytes = (prefix_tag as u64) & pmask;
    if ((packed >> 8) & pmask) != pbytes {
        return None;
    }
    let dlen = total - plen;
    let mut digits = packed >> ((1 + plen) * 8);
    let first = (digits & 0xFF) as u8;
    if first < b'0' || first > b'9' {
        return None;
    }
    if dlen > 1 && first == b'0' {
        return None;
    }
    let mut val = (first - b'0') as usize;
    let mut i = 1;
    while i < dlen {
        digits >>= 8;
        let b = (digits & 0xFF) as u8;
        if b < b'0' || b > b'9' {
            return None;
        }
        val = val * 10 + (b - b'0') as usize;
        i += 1;
    }
    Some(val)
}

#[inline]
fn unpack_short_latin1(packed: u64) -> JsStr {
    let bytes = packed.to_le_bytes();
    let len = bytes[0] as usize;
    let mut units = [0u16; 7];
    let mut i = 0;
    while i < len {
        units[i] = bytes[1 + i] as u16;
        i += 1;
    }
    JsStr::from_slice(&units[..len])
}

#[inline(always)]
fn hash_short_ascii(packed: u64) -> (u64, u8) {
    const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;
    let mut h = (packed ^ 0x9e37_79b9_7f4a_7c15).wrapping_mul(SEED);
    h ^= h >> 33;
    (h, h2_tag(h))
}

#[inline]
fn map_hash_key(k: &MapKey) -> (u64, u8) {
    const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;
    let mut h: u64 = match k {
        MapKey::ShortAscii(packed) => return hash_short_ascii(*packed),
        MapKey::PrefixU32(p) => return hash_short_ascii(pack_short_prefix_u32(*p)),
        MapKey::Int(n) => return hash_int_u32(*n),
        MapKey::Empty | MapKey::Undefined => 1u64.wrapping_mul(SEED),
        MapKey::Null => 2u64.wrapping_mul(SEED),
        MapKey::Bool(b) => (3u64 + *b as u64).wrapping_mul(SEED),
        MapKey::Number(n) => {
            let bits = if *n == 0.0 {
                0.0f64.to_bits()
            } else if n.is_nan() {
                f64::NAN.to_bits()
            } else {
                n.to_bits()
            };
            return hash_f64_bits(bits);
        }
        MapKey::String(s) => {
            let h = s.fast_hash();
            return (h, h2_tag(h));
        }
        MapKey::Symbol(s) => ((s.0 as u64) | (5u64 << 32)).wrapping_mul(SEED),
        MapKey::Object(o) => ((o.0 as u64) | (6u64 << 32)).wrapping_mul(SEED),
        MapKey::BigInt(b) => {
            use std::hash::BuildHasher;
            crate::fxhash::FxBuildHasher::default().hash_one(b)
        }
    };
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    (h, h2_tag(h))
}

/// Insertion-ordered hash map (also backs Set). Deleted entries become
/// tombstones so that walkers keep their position; once tombstones outnumber
/// live entries the vector is compacted and every open cursor is moved to
/// the same logical place, so a Map used as a queue or LRU stays bounded.
#[derive(Clone, Default)]
pub struct MapData {
    pub entries: Vec<MapEntry>,
    /// SwissTable-style 1-byte control array (`CTRL_EMPTY`, `CTRL_DELETED`, or `0x80 | h2`).
    /// Length is `cap + GROUP_WIDTH` (power-of-two `cap >= 16` + 16-byte mirrored tail of
    /// `ctrl[0..16]`) when non-empty, or `0` when empty.
    ctrl: Vec<u8>,
    /// Compact 4-byte entry index array of power-of-two length `cap` (valid where `ctrl[i] >= 0x80`).
    slots: Vec<u32>,
    /// Number of live entries currently indexed in `ctrl`/`slots` (excludes `int_slots` entries).
    buckets_live: usize,
    /// Number of `CTRL_DELETED` tombstones currently in `ctrl`.
    tombstones: usize,
    /// Lazy L1-resident presence bitset for non-negative integer keys in `0..INT_BITS_MAX`
    /// (`-0.0` normalized to `0`). Covers both `int_slots` and any small-int keys in `ctrl`/`slots`.
    pub(crate) int_bits: Vec<u64>,
    /// Direct-indexed entry table (`0` = absent, `ei + 1` = entry index) for dense small
    /// non-negative integer keys `0..int_slots.len()`. Keys in `0..int_slots.len()` are never
    /// placed in `ctrl`/`slots`, giving O(1) sequential add/get/delete with zero hashing.
    pub(crate) int_slots: Vec<u32>,
    /// True iff at least one integer key in `int_slots.len()..INT_SLOTS_MAX` lives in `ctrl`/`slots`.
    has_bucket_small_ints: bool,
    /// Active short-ASCII prefix tag (`0` = inactive; bits `24..32` = `plen` in `1..=3`,
    /// bits `0..24` = `p0 | (p1 << 8) | (p2 << 16)`).
    pub(crate) prefix_tag: u32,
    /// Direct-indexed entry table (`0` = absent, `ei + 1` = entry index) for dense keys of the
    /// form `<prefix_tag><decimal u32>` with `idx < prefix_slots.len()`. Mirrors `int_slots`.
    pub(crate) prefix_slots: Vec<u32>,
    /// True iff at least one `ShortAscii` key matching `prefix_tag` with `idx >= prefix_slots.len()`
    /// lives in `ctrl`/`slots`.
    has_bucket_prefix: bool,
    pub live: usize,
    /// Next `entries` position of each open cursor (iterators, forEach and
    /// the Set methods); `CLOSED` marks a free slot.
    cursors: Vec<usize>,
    free_cursors: Vec<usize>,
}

const CLOSED: usize = usize::MAX;

/// Formats `prefix + decimal(n)` into a stack buffer `[u16; 24]` when it fits,
/// returning `Some(total_len)`. Returns `None` if `prefix.len() + digits > 24`.
#[inline(always)]
fn fmt_prefix_u32_stack(prefix: &[u16], mut n: u32, buf: &mut [u16; 24]) -> Option<usize> {
    const DEC2: &[u8; 200] = b"\
0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";
    let plen = prefix.len();
    let dlen = if n < 10 {
        1
    } else if n < 100 {
        2
    } else if n < 1_000 {
        3
    } else if n < 10_000 {
        4
    } else if n < 100_000 {
        5
    } else if n < 1_000_000 {
        6
    } else if n < 10_000_000 {
        7
    } else if n < 100_000_000 {
        8
    } else if n < 1_000_000_000 {
        9
    } else {
        10
    };
    let total = plen + dlen;
    if total > 24 {
        return None;
    }
    buf[..plen].copy_from_slice(prefix);
    let mut pos = total;
    while n >= 100 {
        let d = ((n % 100) as usize) * 2;
        n /= 100;
        pos -= 2;
        buf[pos] = DEC2[d] as u16;
        buf[pos + 1] = DEC2[d + 1] as u16;
    }
    if n >= 10 {
        let d = (n as usize) * 2;
        pos -= 2;
        buf[pos] = DEC2[d] as u16;
        buf[pos + 1] = DEC2[d + 1] as u16;
    } else {
        buf[pos - 1] = (b'0' + n as u8) as u16;
    }
    Some(total)
}

impl MapData {
    #[inline(always)]
    fn int_bit_get(&self, idx: usize) -> bool {
        let w = idx >> 6;
        w < self.int_bits.len() && (unsafe { *self.int_bits.get_unchecked(w) } >> (idx & 63)) & 1 != 0
    }

    #[inline(always)]
    fn int_bit_set(&mut self, idx: usize) {
        let w = idx >> 6;
        if w >= self.int_bits.len() {
            self.int_bits.resize((w + 1).next_power_of_two().min(INT_BITS_MAX / 64), 0);
        }
        unsafe { *self.int_bits.get_unchecked_mut(w) |= 1u64 << (idx & 63) };
    }

    #[inline(always)]
    fn int_bit_clear(&mut self, idx: usize) {
        let w = idx >> 6;
        if w < self.int_bits.len() {
            unsafe { *self.int_bits.get_unchecked_mut(w) &= !(1u64 << (idx & 63)) };
        }
    }

    /// Grows `int_slots` to cover `idx`, migrating any existing small-int keys in `old_len..new_len`
    /// out of `ctrl`/`slots` so every key in `0..int_slots.len()` lives exclusively in `int_slots`.
    #[cold]
    fn grow_int_slots(&mut self, idx: usize) {
        let old_len = self.int_slots.len();
        let new_len = (idx + 1).next_power_of_two().max(64).min(INT_SLOTS_MAX);
        self.int_slots.resize(new_len, 0);
        let need_words = (new_len + 63) >> 6;
        if self.int_bits.len() < need_words {
            self.int_bits.resize(need_words, 0);
        }
        if self.has_bucket_small_ints {
            let mut moved = false;
            let mut still_has = false;
            for (ei, e) in self.entries.iter().enumerate() {
                if let MapKey::Int(k) = e.key {
                    let ku = k as usize;
                    if ku >= old_len && ku < new_len {
                        self.int_slots[ku] = (ei + 1) as u32;
                        self.buckets_live -= 1;
                        moved = true;
                    } else if ku >= new_len {
                        still_has = true;
                    }
                }
            }
            self.has_bucket_small_ints = still_has;
            if moved {
                if self.buckets_live == 0 {
                    self.ctrl.clear();
                    self.slots.clear();
                    self.tombstones = 0;
                } else {
                    let cap = self.bucket_cap();
                    self.rehash(cap);
                }
            }
        }
    }

    /// Grows `prefix_slots` to cover `idx`, migrating any existing matching `ShortAscii` keys in
    /// `old_len..new_len` out of `ctrl`/`slots` so every matching key in `0..prefix_slots.len()`
    /// lives exclusively in `prefix_slots`.
    #[cold]
    fn grow_prefix_slots(&mut self, idx: usize) {
        let ptag = self.prefix_tag;
        let max_len = prefix_slots_max(ptag);
        let old_len = self.prefix_slots.len();
        let new_len = (idx + 1).next_power_of_two().max(64).min(max_len);
        self.prefix_slots.resize(new_len, 0);
        if self.has_bucket_prefix {
            let mut moved = false;
            let mut still_has = false;
            for (ei, e) in self.entries.iter().enumerate() {
                if let MapKey::ShortAscii(p) = e.key {
                    if let Some(ku) = match_prefix_packed(ptag, p) {
                        if ku >= old_len && ku < new_len {
                            self.prefix_slots[ku] = (ei + 1) as u32;
                            self.buckets_live -= 1;
                            moved = true;
                        } else if ku >= new_len {
                            still_has = true;
                        }
                    }
                }
            }
            self.has_bucket_prefix = still_has;
            if moved {
                if self.buckets_live == 0 {
                    self.ctrl.clear();
                    self.slots.clear();
                    self.tombstones = 0;
                } else {
                    let cap = self.bucket_cap();
                    self.rehash(cap);
                }
            }
        }
    }

    #[inline(always)]
    fn bucket_cap(&self) -> usize {
        self.slots.len()
    }

    /// Writes `val` to `ctrl[idx]` and mirrors it into the 16-byte tail branchlessly.
    #[inline(always)]
    fn set_ctrl(&mut self, idx: usize, val: u8) {
        let cap = self.slots.len();
        let mask = cap - 1;
        debug_assert!(idx < cap && self.ctrl.len() == cap + GROUP_WIDTH);
        let mirrored = (idx.wrapping_sub(GROUP_WIDTH) & mask) + GROUP_WIDTH;
        // SAFETY: `idx < cap`, `mirrored < cap + GROUP_WIDTH == self.ctrl.len()`.
        unsafe {
            *self.ctrl.get_unchecked_mut(idx) = val;
            *self.ctrl.get_unchecked_mut(mirrored) = val;
        }
    }

    /// O(1) SwissTable deletion: writes `CTRL_EMPTY` when no 16-byte group containing `i` could
    /// ever have been full (`was_never_full`), otherwise writes `CTRL_DELETED`.
    #[inline(always)]
    fn erase_ctrl(&mut self, i: usize) {
        let cap = self.bucket_cap();
        let mask = cap - 1;
        let index_before = i.wrapping_sub(GROUP_WIDTH) & mask;
        let empty_before = CtrlGroup::load(&self.ctrl, index_before).match_empty();
        let empty_after = CtrlGroup::load(&self.ctrl, i).match_empty();
        if empty_before.leading_zeros() + empty_after.trailing_zeros() < GROUP_WIDTH as u32 {
            self.set_ctrl(i, CTRL_EMPTY);
        } else {
            self.set_ctrl(i, CTRL_DELETED);
            self.tombstones += 1;
        }
        self.buckets_live -= 1;
    }

    #[inline(always)]
    fn maybe_compact_after_delete(&mut self) {
        let dead = self.entries.len() - self.live;
        if dead > 8 && dead > self.live + self.cursors.len() - self.free_cursors.len() {
            self.compact();
        }
    }

    #[inline(always)]
    fn ensure_bucket_cap(&mut self) {
        let cap = self.bucket_cap();
        if cap == 0 {
            self.rehash(16);
        } else if (self.buckets_live + self.tombstones + 1) * 8 >= cap * 7 {
            self.rehash(((self.buckets_live + 1) * 8) / 7 + 1);
        }
    }

    #[inline]
    fn find_slot(&self, k: &Value, h: u64, tag: u8) -> Option<usize> {
        let cap = self.bucket_cap();
        if cap == 0 {
            return None;
        }
        let mask = cap - 1;
        let mut pos = (h as usize) & mask;
        let mut stride = 0usize;
        loop {
            let g = CtrlGroup::load(&self.ctrl, pos);
            let mut m = g.match_byte(tag);
            while m != 0 {
                let bit = m.trailing_zeros() as usize;
                let i = (pos + bit) & mask;
                let ei = unsafe { *self.slots.get_unchecked(i) } as usize;
                // SAFETY: every full bucket stores a valid entry index.
                let e = unsafe { self.entries.get_unchecked(ei) };
                if e.key.eq_value(k) {
                    return Some(ei);
                }
                m &= m - 1;
            }
            if g.match_empty() != 0 {
                return None;
            }
            stride += GROUP_WIDTH;
            pos = (pos + stride) & mask;
        }
    }

    #[inline]
    pub(crate) fn find_short_ascii(&self, packed: u64) -> Option<usize> {
        if self.prefix_tag != 0 {
            if let Some(idx) = match_prefix_packed(self.prefix_tag, packed) {
                if idx < self.prefix_slots.len() {
                    let slot = unsafe { *self.prefix_slots.get_unchecked(idx) };
                    return if slot == 0 { None } else { Some((slot - 1) as usize) };
                }
                if !self.has_bucket_prefix {
                    return None;
                }
            }
        }
        let cap = self.bucket_cap();
        if cap == 0 {
            return None;
        }
        let (h, tag) = hash_short_ascii(packed);
        let mask = cap - 1;
        let mut pos = (h as usize) & mask;
        let mut stride = 0usize;
        let slots_ptr = self.slots.as_ptr();
        let entries_ptr = self.entries.as_ptr();
        loop {
            let g = CtrlGroup::load(&self.ctrl, pos);
            let mut m = g.match_byte(tag);
            while m != 0 {
                let bit = m.trailing_zeros() as usize;
                let i = (pos + bit) & mask;
                // SAFETY: `i < cap == self.slots.len()`, `ei < self.entries.len()`.
                let ei = unsafe { *slots_ptr.add(i) } as usize;
                let e = unsafe { &*entries_ptr.add(ei) };
                if matches!(e.key, MapKey::ShortAscii(p) if p == packed) {
                    return Some(ei);
                }
                m &= m - 1;
            }
            if g.match_empty() != 0 {
                return None;
            }
            stride += GROUP_WIDTH;
            pos = (pos + stride) & mask;
        }
    }

    #[inline]
    pub(crate) fn get_short_ascii(&self, packed: u64) -> Option<&Value> {
        let ei = self.find_short_ascii(packed)?;
        Some(&unsafe { self.entries.get_unchecked(ei) }.val)
    }

    #[inline]
    pub(crate) fn set_short_ascii(&mut self, packed: u64, v: Value) -> bool {
        if self.prefix_tag != 0 {
            if let Some(idx) = match_prefix_packed(self.prefix_tag, packed) {
                let max_len = prefix_slots_max(self.prefix_tag);
                if idx >= self.prefix_slots.len()
                    && idx < max_len
                    && idx <= self.prefix_slots.len() + INT_SLOTS_GROW_WINDOW
                {
                    self.grow_prefix_slots(idx);
                }
                if idx < self.prefix_slots.len() {
                    let slot = unsafe { *self.prefix_slots.get_unchecked(idx) };
                    if slot != 0 {
                        unsafe { self.entries.get_unchecked_mut((slot - 1) as usize) }.val = v;
                        return false;
                    }
                    let ei = self.entries.len();
                    self.entries.push(MapEntry { key: MapKey::ShortAscii(packed), val: v });
                    unsafe { *self.prefix_slots.get_unchecked_mut(idx) = (ei + 1) as u32 };
                    self.live += 1;
                    return true;
                }
                self.has_bucket_prefix = true;
            }
        }
        let (h, tag) = hash_short_ascii(packed);
        let cap = self.bucket_cap();
        if cap > 0 {
            let mask = cap - 1;
            let mut pos = (h as usize) & mask;
            let mut stride = 0usize;
            let mut first_del = usize::MAX;
            let slots_ptr = self.slots.as_ptr();
            let entries_ptr = self.entries.as_mut_ptr();
            loop {
                let g = CtrlGroup::load(&self.ctrl, pos);
                let mut m = g.match_byte(tag);
                while m != 0 {
                    let bit = m.trailing_zeros() as usize;
                    let i = (pos + bit) & mask;
                    // SAFETY: `i < cap == self.slots.len()`, `ei < self.entries.len()`.
                    let ei = unsafe { *slots_ptr.add(i) } as usize;
                    let e = unsafe { &mut *entries_ptr.add(ei) };
                    if matches!(e.key, MapKey::ShortAscii(p) if p == packed) {
                        e.val = v;
                        return false;
                    }
                    m &= m - 1;
                }
                let empty = g.match_empty();
                if empty != 0 {
                    let dst = if first_del != usize::MAX {
                        self.tombstones -= 1;
                        first_del
                    } else if self.tombstones != 0 {
                        let del = g.match_empty_or_deleted() ^ empty;
                        if del != 0 {
                            self.tombstones -= 1;
                            (pos + del.trailing_zeros() as usize) & mask
                        } else {
                            if (self.buckets_live + self.tombstones + 1) * 8 >= cap * 7 {
                                self.rehash(((self.buckets_live + 1) * 8) / 7 + 1);
                                return self.insert_fresh_key(MapKey::ShortAscii(packed), v, h, tag);
                            }
                            (pos + empty.trailing_zeros() as usize) & mask
                        }
                    } else {
                        if (self.buckets_live + 1) * 8 >= cap * 7 {
                            self.rehash(((self.buckets_live + 1) * 8) / 7 + 1);
                            return self.insert_fresh_key(MapKey::ShortAscii(packed), v, h, tag);
                        }
                        (pos + empty.trailing_zeros() as usize) & mask
                    };
                    let ei = self.entries.len();
                    self.entries.push(MapEntry { key: MapKey::ShortAscii(packed), val: v });
                    self.set_ctrl(dst, tag);
                    unsafe { *self.slots.get_unchecked_mut(dst) = ei as u32 };
                    self.buckets_live += 1;
                    self.live += 1;
                    return true;
                }
                if first_del == usize::MAX && self.tombstones != 0 {
                    let del = g.match_empty_or_deleted();
                    if del != 0 {
                        first_del = (pos + del.trailing_zeros() as usize) & mask;
                    }
                }
                stride += GROUP_WIDTH;
                pos = (pos + stride) & mask;
            }
        }
        self.rehash(16);
        self.insert_fresh_key(MapKey::ShortAscii(packed), v, h, tag)
    }

    #[inline]
    pub(crate) fn delete_short_ascii(&mut self, packed: u64) -> bool {
        if self.prefix_tag != 0 {
            if let Some(idx) = match_prefix_packed(self.prefix_tag, packed) {
                if idx < self.prefix_slots.len() {
                    let slot = unsafe { *self.prefix_slots.get_unchecked(idx) };
                    if slot == 0 {
                        return false;
                    }
                    unsafe { *self.prefix_slots.get_unchecked_mut(idx) = 0 };
                    let ei = (slot - 1) as usize;
                    unsafe {
                        *self.entries.get_unchecked_mut(ei) = MapEntry { key: MapKey::Empty, val: Value::Undefined };
                    }
                    self.live -= 1;
                    self.maybe_compact_after_delete();
                    return true;
                }
                if !self.has_bucket_prefix {
                    return false;
                }
            }
        }
        let cap = self.bucket_cap();
        if cap == 0 {
            return false;
        }
        let (h, tag) = hash_short_ascii(packed);
        let mask = cap - 1;
        let mut pos = (h as usize) & mask;
        let mut stride = 0usize;
        let slots_ptr = self.slots.as_ptr();
        let entries_ptr = self.entries.as_mut_ptr();
        loop {
            let g = CtrlGroup::load(&self.ctrl, pos);
            let mut m = g.match_byte(tag);
            while m != 0 {
                let bit = m.trailing_zeros() as usize;
                let i = (pos + bit) & mask;
                // SAFETY: `i < cap == self.slots.len()`, `ei < self.entries.len()`.
                let ei = unsafe { *slots_ptr.add(i) } as usize;
                let e = unsafe { &mut *entries_ptr.add(ei) };
                if matches!(e.key, MapKey::ShortAscii(p) if p == packed) {
                    *e = MapEntry { key: MapKey::Empty, val: Value::Undefined };
                    self.erase_ctrl(i);
                    self.live -= 1;
                    self.maybe_compact_after_delete();
                    return true;
                }
                m &= m - 1;
            }
            if g.match_empty() != 0 {
                return false;
            }
            stride += GROUP_WIDTH;
            pos = (pos + stride) & mask;
        }
    }

    #[inline]
    pub(crate) fn add_if_absent_short_ascii(&mut self, packed: u64) -> bool {
        if self.prefix_tag != 0 {
            if let Some(idx) = match_prefix_packed(self.prefix_tag, packed) {
                let max_len = prefix_slots_max(self.prefix_tag);
                if idx >= self.prefix_slots.len()
                    && idx < max_len
                    && idx <= self.prefix_slots.len() + INT_SLOTS_GROW_WINDOW
                {
                    self.grow_prefix_slots(idx);
                }
                if idx < self.prefix_slots.len() {
                    if unsafe { *self.prefix_slots.get_unchecked(idx) } != 0 {
                        return false;
                    }
                    let ei = self.entries.len();
                    self.entries.push(MapEntry { key: MapKey::ShortAscii(packed), val: Value::Undefined });
                    unsafe { *self.prefix_slots.get_unchecked_mut(idx) = (ei + 1) as u32 };
                    self.live += 1;
                    return true;
                }
                self.has_bucket_prefix = true;
            }
        }
        let (h, tag) = hash_short_ascii(packed);
        let cap = self.bucket_cap();
        if cap > 0 {
            let mask = cap - 1;
            let mut pos = (h as usize) & mask;
            let mut stride = 0usize;
            let mut first_del = usize::MAX;
            let slots_ptr = self.slots.as_ptr();
            let entries_ptr = self.entries.as_ptr();
            loop {
                let g = CtrlGroup::load(&self.ctrl, pos);
                let mut m = g.match_byte(tag);
                while m != 0 {
                    let bit = m.trailing_zeros() as usize;
                    let i = (pos + bit) & mask;
                    // SAFETY: `i < cap == self.slots.len()`, `ei < self.entries.len()`.
                    let ei = unsafe { *slots_ptr.add(i) } as usize;
                    let e = unsafe { &*entries_ptr.add(ei) };
                    if matches!(e.key, MapKey::ShortAscii(p) if p == packed) {
                        return false;
                    }
                    m &= m - 1;
                }
                let empty = g.match_empty();
                if empty != 0 {
                    let dst = if first_del != usize::MAX {
                        self.tombstones -= 1;
                        first_del
                    } else if self.tombstones != 0 {
                        let del = g.match_empty_or_deleted() ^ empty;
                        if del != 0 {
                            self.tombstones -= 1;
                            (pos + del.trailing_zeros() as usize) & mask
                        } else {
                            if (self.buckets_live + self.tombstones + 1) * 8 >= cap * 7 {
                                self.rehash(((self.buckets_live + 1) * 8) / 7 + 1);
                                return self.insert_fresh_key(MapKey::ShortAscii(packed), Value::Undefined, h, tag);
                            }
                            (pos + empty.trailing_zeros() as usize) & mask
                        }
                    } else {
                        if (self.buckets_live + 1) * 8 >= cap * 7 {
                            self.rehash(((self.buckets_live + 1) * 8) / 7 + 1);
                            return self.insert_fresh_key(MapKey::ShortAscii(packed), Value::Undefined, h, tag);
                        }
                        (pos + empty.trailing_zeros() as usize) & mask
                    };
                    let ei = self.entries.len();
                    self.entries.push(MapEntry { key: MapKey::ShortAscii(packed), val: Value::Undefined });
                    self.set_ctrl(dst, tag);
                    unsafe { *self.slots.get_unchecked_mut(dst) = ei as u32 };
                    self.buckets_live += 1;
                    self.live += 1;
                    return true;
                }
                if first_del == usize::MAX && self.tombstones != 0 {
                    let del = g.match_empty_or_deleted();
                    if del != 0 {
                        first_del = (pos + del.trailing_zeros() as usize) & mask;
                    }
                }
                stride += GROUP_WIDTH;
                pos = (pos + stride) & mask;
            }
        }
        self.rehash(16);
        self.insert_fresh_key(MapKey::ShortAscii(packed), Value::Undefined, h, tag)
    }

    #[inline]
    pub(crate) fn get_short_prefix_u32(&self, packed_prefix_and_key: u64) -> Option<&Value> {
        let ptag = (packed_prefix_and_key >> 32) as u32;
        if self.prefix_tag == ptag {
            let idx = packed_prefix_and_key as u32 as usize;
            if idx < self.prefix_slots.len() {
                let slot = unsafe { *self.prefix_slots.get_unchecked(idx) };
                return if slot == 0 {
                    None
                } else {
                    Some(&unsafe { self.entries.get_unchecked((slot - 1) as usize) }.val)
                };
            }
            if !self.has_bucket_prefix {
                return None;
            }
        }
        self.get_short_ascii(pack_short_prefix_u32(packed_prefix_and_key))
    }

    #[inline]
    pub(crate) fn has_short_prefix_u32(&self, packed_prefix_and_key: u64) -> bool {
        let ptag = (packed_prefix_and_key >> 32) as u32;
        if self.prefix_tag == ptag {
            let idx = packed_prefix_and_key as u32 as usize;
            if idx < self.prefix_slots.len() {
                return unsafe { *self.prefix_slots.get_unchecked(idx) } != 0;
            }
            if !self.has_bucket_prefix {
                return false;
            }
        }
        self.find_short_ascii(pack_short_prefix_u32(packed_prefix_and_key)).is_some()
    }

    #[inline]
    pub(crate) fn set_short_prefix_u32(&mut self, packed_prefix_and_key: u64, v: Value) -> bool {
        let ptag = (packed_prefix_and_key >> 32) as u32;
        let idx = packed_prefix_and_key as u32 as usize;
        if self.prefix_tag == 0 && idx <= INT_SLOTS_GROW_WINDOW && idx < prefix_slots_max(ptag) {
            self.prefix_tag = ptag;
            self.has_bucket_prefix = self.buckets_live > 0;
            self.grow_prefix_slots(idx);
        }
        if self.prefix_tag == ptag {
            let max_len = prefix_slots_max(ptag);
            if idx >= self.prefix_slots.len()
                && idx < max_len
                && idx <= self.prefix_slots.len() + INT_SLOTS_GROW_WINDOW
            {
                self.grow_prefix_slots(idx);
            }
            if idx < self.prefix_slots.len() {
                let slot = unsafe { *self.prefix_slots.get_unchecked(idx) };
                if slot != 0 {
                    unsafe { self.entries.get_unchecked_mut((slot - 1) as usize) }.val = v;
                    return false;
                }
                if self.entries.len() == self.entries.capacity()
                    && self.entries.len() >= 1024
                    && (self.entries.len() - self.live) * 3 >= self.entries.len()
                {
                    self.compact();
                }
                let ei = self.entries.len();
                self.entries.push(MapEntry { key: MapKey::PrefixU32(packed_prefix_and_key), val: v });
                unsafe { *self.prefix_slots.get_unchecked_mut(idx) = (ei + 1) as u32 };
                self.live += 1;
                return true;
            }
        }
        self.set_short_ascii(pack_short_prefix_u32(packed_prefix_and_key), v)
    }

    #[inline]
    pub(crate) fn delete_short_prefix_u32(&mut self, packed_prefix_and_key: u64) -> bool {
        let ptag = (packed_prefix_and_key >> 32) as u32;
        if self.prefix_tag == ptag {
            let idx = packed_prefix_and_key as u32 as usize;
            if idx < self.prefix_slots.len() {
                let slot = unsafe { *self.prefix_slots.get_unchecked(idx) };
                if slot == 0 {
                    return false;
                }
                unsafe { *self.prefix_slots.get_unchecked_mut(idx) = 0 };
                let ei = (slot - 1) as usize;
                unsafe {
                    *self.entries.get_unchecked_mut(ei) = MapEntry { key: MapKey::Empty, val: Value::Undefined };
                }
                self.live -= 1;
                self.maybe_compact_after_delete();
                return true;
            }
            if !self.has_bucket_prefix {
                return false;
            }
        }
        self.delete_short_ascii(pack_short_prefix_u32(packed_prefix_and_key))
    }

    #[inline]
    pub(crate) fn add_if_absent_short_prefix_u32(&mut self, packed_prefix_and_key: u64) -> bool {
        let ptag = (packed_prefix_and_key >> 32) as u32;
        let idx = packed_prefix_and_key as u32 as usize;
        if self.prefix_tag == 0 && idx <= INT_SLOTS_GROW_WINDOW && idx < prefix_slots_max(ptag) {
            self.prefix_tag = ptag;
            self.has_bucket_prefix = self.buckets_live > 0;
            self.grow_prefix_slots(idx);
        }
        if self.prefix_tag == ptag {
            let max_len = prefix_slots_max(ptag);
            if idx >= self.prefix_slots.len()
                && idx < max_len
                && idx <= self.prefix_slots.len() + INT_SLOTS_GROW_WINDOW
            {
                self.grow_prefix_slots(idx);
            }
            if idx < self.prefix_slots.len() {
                if unsafe { *self.prefix_slots.get_unchecked(idx) } != 0 {
                    return false;
                }
                let ei = self.entries.len();
                self.entries.push(MapEntry { key: MapKey::PrefixU32(packed_prefix_and_key), val: Value::Undefined });
                unsafe { *self.prefix_slots.get_unchecked_mut(idx) = (ei + 1) as u32 };
                self.live += 1;
                return true;
            }
        }
        self.add_if_absent_short_ascii(pack_short_prefix_u32(packed_prefix_and_key))
    }

    #[inline]
    fn set_small_int(&mut self, idx: usize, v: Value) -> bool {
        if idx >= self.int_slots.len() && idx <= self.int_slots.len() + INT_SLOTS_GROW_WINDOW {
            self.grow_int_slots(idx);
        }
        if idx < self.int_slots.len() {
            let slot = unsafe { *self.int_slots.get_unchecked(idx) };
            if slot != 0 {
                unsafe { self.entries.get_unchecked_mut((slot - 1) as usize) }.val = v;
                return false;
            }
            let ei = self.entries.len();
            self.entries.push(MapEntry { key: MapKey::Int(idx as u32), val: v });
            unsafe { *self.int_slots.get_unchecked_mut(idx) = (ei + 1) as u32 };
            self.int_bit_set(idx);
            self.live += 1;
            return true;
        }
        let (h, tag) = hash_int_u32(idx as u32);
        if !self.int_bit_get(idx) {
            self.int_bit_set(idx);
            self.has_bucket_small_ints = true;
            self.ensure_bucket_cap();
            return self.insert_fresh_key(MapKey::Int(idx as u32), v, h, tag);
        }
        let mask = self.bucket_cap() - 1;
        let mut pos = (h as usize) & mask;
        let mut stride = 0usize;
        loop {
            let mut m = match_byte(&self.ctrl, pos, tag);
            while m != 0 {
                let bit = m.trailing_zeros() as usize;
                let i = (pos + bit) & mask;
                let ei = unsafe { *self.slots.get_unchecked(i) } as usize;
                let e = unsafe { self.entries.get_unchecked_mut(ei) };
                if matches!(e.key, MapKey::Int(k) if k as usize == idx) {
                    e.val = v;
                    return false;
                }
                m &= m - 1;
            }
            if match_byte(&self.ctrl, pos, CTRL_EMPTY) != 0 {
                break;
            }
            stride += GROUP_WIDTH;
            pos = (pos + stride) & mask;
        }
        self.ensure_bucket_cap();
        self.insert_fresh_key(MapKey::Int(idx as u32), v, h, tag)
    }

    #[inline]
    pub(crate) fn add_if_absent_small_int(&mut self, idx: usize) -> bool {
        if idx >= self.int_slots.len() && idx <= self.int_slots.len() + INT_SLOTS_GROW_WINDOW {
            self.grow_int_slots(idx);
        }
        if idx < self.int_slots.len() {
            if unsafe { *self.int_slots.get_unchecked(idx) } != 0 {
                return false;
            }
            if self.entries.len() == self.entries.capacity()
                && self.entries.len() >= 1024
                && (self.entries.len() - self.live) * 3 >= self.entries.len()
            {
                self.compact();
            }
            let ei = self.entries.len();
            self.entries.push(MapEntry { key: MapKey::Int(idx as u32), val: Value::Undefined });
            unsafe { *self.int_slots.get_unchecked_mut(idx) = (ei + 1) as u32 };
            self.int_bit_set(idx);
            self.live += 1;
            return true;
        }
        if self.int_bit_get(idx) {
            return false;
        }
        self.int_bit_set(idx);
        self.has_bucket_small_ints = true;
        let (h, tag) = hash_int_u32(idx as u32);
        self.ensure_bucket_cap();
        self.insert_fresh_key(MapKey::Int(idx as u32), Value::Undefined, h, tag)
    }

    #[inline]
    pub(crate) fn delete_small_int(&mut self, idx: usize) -> bool {
        if idx < self.int_slots.len() {
            let slot = unsafe { *self.int_slots.get_unchecked(idx) };
            if slot == 0 {
                return false;
            }
            unsafe { *self.int_slots.get_unchecked_mut(idx) = 0 };
            self.int_bit_clear(idx);
            let ei = (slot - 1) as usize;
            unsafe {
                *self.entries.get_unchecked_mut(ei) = MapEntry { key: MapKey::Empty, val: Value::Undefined };
            }
            self.live -= 1;
            self.maybe_compact_after_delete();
            return true;
        }
        if !self.int_bit_get(idx) {
            return false;
        }
        let cap = self.bucket_cap();
        if cap == 0 {
            return false;
        }
        let (h, tag) = hash_int_u32(idx as u32);
        let mask = cap - 1;
        let mut pos = (h as usize) & mask;
        let mut stride = 0usize;
        loop {
            let mut m = match_byte(&self.ctrl, pos, tag);
            while m != 0 {
                let bit = m.trailing_zeros() as usize;
                let i = (pos + bit) & mask;
                let ei = unsafe { *self.slots.get_unchecked(i) } as usize;
                if matches!(unsafe { self.entries.get_unchecked(ei) }.key, MapKey::Int(k) if k as usize == idx) {
                    self.int_bit_clear(idx);
                    unsafe {
                        *self.entries.get_unchecked_mut(ei) = MapEntry { key: MapKey::Empty, val: Value::Undefined };
                    }
                    self.erase_ctrl(i);
                    self.live -= 1;
                    self.maybe_compact_after_delete();
                    return true;
                }
                m &= m - 1;
            }
            if match_byte(&self.ctrl, pos, CTRL_EMPTY) != 0 {
                return false;
            }
            stride += GROUP_WIDTH;
            pos = (pos + stride) & mask;
        }
    }

    #[cold]
    #[inline(never)]
    fn rehash(&mut self, min_cap: usize) {
        let cap = min_cap.max(16).next_power_of_two();
        if self.slots.len() == cap {
            self.ctrl.fill(CTRL_EMPTY);
        } else {
            self.ctrl = vec![CTRL_EMPTY; cap + GROUP_WIDTH];
            self.slots = vec![0; cap];
        }
        self.tombstones = 0;
        let mask = cap - 1;
        let int_len = self.int_slots.len();
        let ptag = self.prefix_tag;
        let pslots_len = self.prefix_slots.len();
        for ei in 0..self.entries.len() {
            let (h, tag) = {
                // SAFETY: `ei < self.entries.len()`.
                let entry = unsafe { self.entries.get_unchecked(ei) };
                if entry.key.is_empty() {
                    continue;
                }
                if let MapKey::Int(k) = entry.key {
                    if (k as usize) < int_len {
                        continue;
                    }
                } else if ptag != 0 {
                    match entry.key {
                        MapKey::PrefixU32(p) if (p >> 32) as u32 == ptag && (p as u32 as usize) < pslots_len => {
                            continue;
                        }
                        MapKey::ShortAscii(p) => {
                            if let Some(ku) = match_prefix_packed(ptag, p) {
                                if ku < pslots_len {
                                    continue;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                map_hash_key(&entry.key)
            };
            let mut pos = (h as usize) & mask;
            let mut stride = 0usize;
            let dst = loop {
                let empty = match_byte(&self.ctrl, pos, CTRL_EMPTY);
                if empty != 0 {
                    break (pos + empty.trailing_zeros() as usize) & mask;
                }
                stride += GROUP_WIDTH;
                pos = (pos + stride) & mask;
            };
            self.set_ctrl(dst, tag);
            unsafe { *self.slots.get_unchecked_mut(dst) = ei as u32 };
        }
    }

    #[inline]
    pub fn get(&self, k: &Value) -> Option<&Value> {
        if let Value::String(s) = k {
            if s.len() <= 7 {
                if let Some(packed) = pack_short_latin1_u16(s.as_slice()) {
                    return self.get_short_ascii(packed);
                }
            }
        } else if let Some(idx) = small_int_key(k) {
            if idx < self.int_slots.len() {
                let slot = unsafe { *self.int_slots.get_unchecked(idx) };
                if slot == 0 {
                    return None;
                }
                return Some(&unsafe { self.entries.get_unchecked((slot - 1) as usize) }.val);
            }
            if !self.int_bit_get(idx) {
                return None;
            }
        }
        let (h, tag) = map_hash_value(k);
        let ei = self.find_slot(k, h, tag)?;
        Some(&unsafe { self.entries.get_unchecked(ei) }.val)
    }

    #[inline]
    pub fn has(&self, k: &Value) -> bool {
        if let Value::String(s) = k {
            if s.len() <= 7 {
                if let Some(packed) = pack_short_latin1_u16(s.as_slice()) {
                    return self.find_short_ascii(packed).is_some();
                }
            }
        } else if let Some(idx) = small_int_key(k) {
            return self.int_bit_get(idx);
        }
        let (h, tag) = map_hash_value(k);
        self.find_slot(k, h, tag).is_some()
    }

    /// Inserts or updates a pre-canonicalized `MapKey`.
    #[inline]
    pub fn set_key(&mut self, k: MapKey, v: Value) -> bool {
        match k {
            MapKey::Empty => false,
            MapKey::ShortAscii(packed) => self.set_short_ascii(packed, v),
            MapKey::PrefixU32(p) => self.set_short_prefix_u32(p, v),
            MapKey::Int(idx) => self.set_small_int(idx as usize, v),
            other => self.set(other.to_value(), v),
        }
    }

    /// Inserts or updates `k -> v`. Returns `true` if a new entry was inserted.
    #[inline]
    pub fn set(&mut self, k: Value, v: Value) -> bool {
        if let Value::String(ref s) = k {
            if s.len() <= 7 {
                if let Some(packed) = pack_short_latin1_u16(s.as_slice()) {
                    return self.set_short_ascii(packed, v);
                }
            }
        } else if let Some(idx) = small_int_key(&k) {
            return self.set_small_int(idx, v);
        }
        let (h, tag) = map_hash_value(&k);
        let cap = self.bucket_cap();
        if cap > 0 {
            let mask = cap - 1;
            let mut pos = (h as usize) & mask;
            let mut stride = 0usize;
            let mut first_del = usize::MAX;
            loop {
                let mut m = match_byte(&self.ctrl, pos, tag);
                while m != 0 {
                    let bit = m.trailing_zeros() as usize;
                    let i = (pos + bit) & mask;
                    let ei = unsafe { *self.slots.get_unchecked(i) } as usize;
                    let e = unsafe { self.entries.get_unchecked_mut(ei) };
                    if e.key.eq_value(&k) {
                        e.val = v;
                        return false;
                    }
                    m &= m - 1;
                }
                let empty = match_byte(&self.ctrl, pos, CTRL_EMPTY);
                if empty != 0 {
                    let dst = if first_del != usize::MAX {
                        self.tombstones -= 1;
                        first_del
                    } else {
                        let eod = match_empty_or_deleted(&self.ctrl, pos);
                        let cand = (pos + eod.trailing_zeros() as usize) & mask;
                        if unsafe { *self.ctrl.get_unchecked(cand) } == CTRL_DELETED {
                            self.tombstones -= 1;
                            cand
                        } else {
                            if (self.buckets_live + self.tombstones + 1) * 8 >= cap * 7 {
                                self.rehash(((self.buckets_live + 1) * 8) / 7 + 1);
                                return self.insert_fresh(k, v, h, tag);
                            }
                            cand
                        }
                    };
                    let ei = self.entries.len();
                    self.entries.push(MapEntry { key: MapKey::from_value(k), val: v });
                    self.set_ctrl(dst, tag);
                    unsafe { *self.slots.get_unchecked_mut(dst) = ei as u32 };
                    self.buckets_live += 1;
                    self.live += 1;
                    return true;
                }
                if first_del == usize::MAX {
                    let del = match_empty_or_deleted(&self.ctrl, pos);
                    if del != 0 {
                        first_del = (pos + del.trailing_zeros() as usize) & mask;
                    }
                }
                stride += GROUP_WIDTH;
                pos = (pos + stride) & mask;
            }
        }
        self.rehash(16);
        self.insert_fresh(k, v, h, tag)
    }

    /// Updates or inserts a UTF-16 string key from a stack slice without allocating a `JsStr`
    /// when the key is already present in the map. Returns `true` if a new entry was inserted.
    #[inline]
    pub fn set_str_slice(&mut self, units: &[u16], v: Value) -> bool {
        if let Some(packed) = pack_short_latin1_u16(units) {
            return self.set_short_ascii(packed, v);
        }
        let h = JsStr::hash_units(units);
        let tag = h2_tag(h);
        let cap = self.bucket_cap();
        if cap > 0 {
            let mask = cap - 1;
            let mut pos = (h as usize) & mask;
            let mut stride = 0usize;
            let mut first_del = usize::MAX;
            loop {
                let mut m = match_byte(&self.ctrl, pos, tag);
                while m != 0 {
                    let bit = m.trailing_zeros() as usize;
                    let i = (pos + bit) & mask;
                    let ei = unsafe { *self.slots.get_unchecked(i) } as usize;
                    let e = unsafe { self.entries.get_unchecked_mut(ei) };
                    if let MapKey::String(s) = &e.key {
                        if s.len() == units.len() && s.as_slice() == units {
                            e.val = v;
                            return false;
                        }
                    }
                    m &= m - 1;
                }
                let empty = match_byte(&self.ctrl, pos, CTRL_EMPTY);
                if empty != 0 {
                    let s = JsStr::from_slice(units);
                    s.set_hash(h);
                    let dst = if first_del != usize::MAX {
                        self.tombstones -= 1;
                        first_del
                    } else {
                        let eod = match_empty_or_deleted(&self.ctrl, pos);
                        let cand = (pos + eod.trailing_zeros() as usize) & mask;
                        if unsafe { *self.ctrl.get_unchecked(cand) } == CTRL_DELETED {
                            self.tombstones -= 1;
                            cand
                        } else {
                            if (self.buckets_live + self.tombstones + 1) * 8 >= cap * 7 {
                                self.rehash(((self.buckets_live + 1) * 8) / 7 + 1);
                                return self.insert_fresh_key(MapKey::String(s), v, h, tag);
                            }
                            cand
                        }
                    };
                    let ei = self.entries.len();
                    self.entries.push(MapEntry { key: MapKey::String(s), val: v });
                    self.set_ctrl(dst, tag);
                    unsafe { *self.slots.get_unchecked_mut(dst) = ei as u32 };
                    self.buckets_live += 1;
                    self.live += 1;
                    return true;
                }
                if first_del == usize::MAX {
                    let del = match_empty_or_deleted(&self.ctrl, pos);
                    if del != 0 {
                        first_del = (pos + del.trailing_zeros() as usize) & mask;
                    }
                }
                stride += GROUP_WIDTH;
                pos = (pos + stride) & mask;
            }
        }
        let s = JsStr::from_slice(units);
        s.set_hash(h);
        self.rehash(16);
        self.insert_fresh_key(MapKey::String(s), v, h, tag)
    }

    #[inline]
    fn find_str_slice(&self, units: &[u16]) -> Option<usize> {
        if let Some(packed) = pack_short_latin1_u16(units) {
            return self.find_short_ascii(packed);
        }
        let cap = self.bucket_cap();
        if cap == 0 {
            return None;
        }
        let h = JsStr::hash_units(units);
        let tag = h2_tag(h);
        let mask = cap - 1;
        let mut pos = (h as usize) & mask;
        let mut stride = 0usize;
        loop {
            let mut m = match_byte(&self.ctrl, pos, tag);
            while m != 0 {
                let bit = m.trailing_zeros() as usize;
                let i = (pos + bit) & mask;
                let ei = unsafe { *self.slots.get_unchecked(i) } as usize;
                let e = unsafe { self.entries.get_unchecked(ei) };
                if let MapKey::String(s) = &e.key {
                    if s.len() == units.len() && s.as_slice() == units {
                        return Some(ei);
                    }
                }
                m &= m - 1;
            }
            if match_byte(&self.ctrl, pos, CTRL_EMPTY) != 0 {
                return None;
            }
            stride += GROUP_WIDTH;
            pos = (pos + stride) & mask;
        }
    }

    /// Looks up a UTF-16 string key from a stack slice with zero `JsStr` allocation.
    #[inline]
    pub fn get_str_slice(&self, units: &[u16]) -> Option<&Value> {
        let ei = self.find_str_slice(units)?;
        Some(&unsafe { self.entries.get_unchecked(ei) }.val)
    }

    /// Tests presence of a UTF-16 string key from a stack slice with zero `JsStr` allocation.
    #[inline]
    pub fn has_str_slice(&self, units: &[u16]) -> bool {
        self.find_str_slice(units).is_some()
    }

    /// Deletes a UTF-16 string key from a stack slice with zero `JsStr` allocation.
    #[inline]
    pub fn delete_str_slice(&mut self, units: &[u16]) -> bool {
        if let Some(packed) = pack_short_latin1_u16(units) {
            return self.delete_short_ascii(packed);
        }
        let cap = self.bucket_cap();
        if cap == 0 {
            return false;
        }
        let h = JsStr::hash_units(units);
        let tag = h2_tag(h);
        let mask = cap - 1;
        let mut pos = (h as usize) & mask;
        let mut stride = 0usize;
        loop {
            let mut m = match_byte(&self.ctrl, pos, tag);
            while m != 0 {
                let bit = m.trailing_zeros() as usize;
                let i = (pos + bit) & mask;
                let ei = unsafe { *self.slots.get_unchecked(i) } as usize;
                let matched = matches!(
                    &unsafe { self.entries.get_unchecked(ei) }.key,
                    MapKey::String(s) if s.len() == units.len() && s.as_slice() == units
                );
                if matched {
                    unsafe {
                        *self.entries.get_unchecked_mut(ei) = MapEntry { key: MapKey::Empty, val: Value::Undefined };
                    }
                    self.erase_ctrl(i);
                    self.live -= 1;
                    self.maybe_compact_after_delete();
                    return true;
                }
                m &= m - 1;
            }
            if match_byte(&self.ctrl, pos, CTRL_EMPTY) != 0 {
                return false;
            }
            stride += GROUP_WIDTH;
            pos = (pos + stride) & mask;
        }
    }

    /// Inserts a UTF-16 string key if absent (`Set.prototype.add`), with zero `JsStr` allocation on hit.
    #[inline]
    pub fn add_if_absent_str_slice(&mut self, units: &[u16]) -> bool {
        if let Some(packed) = pack_short_latin1_u16(units) {
            return self.add_if_absent_short_ascii(packed);
        }
        let h = JsStr::hash_units(units);
        let tag = h2_tag(h);
        let cap = self.bucket_cap();
        if cap > 0 {
            let mask = cap - 1;
            let mut pos = (h as usize) & mask;
            let mut stride = 0usize;
            let mut first_del = usize::MAX;
            loop {
                let mut m = match_byte(&self.ctrl, pos, tag);
                while m != 0 {
                    let bit = m.trailing_zeros() as usize;
                    let i = (pos + bit) & mask;
                    let ei = unsafe { *self.slots.get_unchecked(i) } as usize;
                    if let MapKey::String(s) = &unsafe { self.entries.get_unchecked(ei) }.key {
                        if s.len() == units.len() && s.as_slice() == units {
                            return false;
                        }
                    }
                    m &= m - 1;
                }
                let empty = match_byte(&self.ctrl, pos, CTRL_EMPTY);
                if empty != 0 {
                    let s = JsStr::from_slice(units);
                    s.set_hash(h);
                    let dst = if first_del != usize::MAX {
                        self.tombstones -= 1;
                        first_del
                    } else {
                        let eod = match_empty_or_deleted(&self.ctrl, pos);
                        let cand = (pos + eod.trailing_zeros() as usize) & mask;
                        if unsafe { *self.ctrl.get_unchecked(cand) } == CTRL_DELETED {
                            self.tombstones -= 1;
                            cand
                        } else {
                            if (self.buckets_live + self.tombstones + 1) * 8 >= cap * 7 {
                                self.rehash(((self.buckets_live + 1) * 8) / 7 + 1);
                                return self.insert_fresh_key(MapKey::String(s), Value::Undefined, h, tag);
                            }
                            cand
                        }
                    };
                    let ei = self.entries.len();
                    self.entries.push(MapEntry { key: MapKey::String(s), val: Value::Undefined });
                    self.set_ctrl(dst, tag);
                    unsafe { *self.slots.get_unchecked_mut(dst) = ei as u32 };
                    self.buckets_live += 1;
                    self.live += 1;
                    return true;
                }
                if first_del == usize::MAX {
                    let del = match_empty_or_deleted(&self.ctrl, pos);
                    if del != 0 {
                        first_del = (pos + del.trailing_zeros() as usize) & mask;
                    }
                }
                stride += GROUP_WIDTH;
                pos = (pos + stride) & mask;
            }
        }
        let s = JsStr::from_slice(units);
        s.set_hash(h);
        self.rehash(16);
        self.insert_fresh_key(MapKey::String(s), Value::Undefined, h, tag)
    }

    /// Updates or inserts `prefix + decimal(n)` directly (zero `JsStr` alloc for short Latin-1 keys).
    #[inline]
    pub fn set_prefix_u32(&mut self, prefix: &[u16], n: u32, v: Value) -> bool {
        if let Some(packed) = pack_prefix_u32(prefix, n) {
            return self.set_short_ascii(packed, v);
        }
        let mut buf = [0u16; 24];
        if let Some(total) = fmt_prefix_u32_stack(prefix, n, &mut buf) {
            return self.set_str_slice(&buf[..total], v);
        }
        let k = Value::String(JsStr::from_prefix_u32(prefix, n));
        self.set(k, v)
    }

    /// Looks up `prefix + decimal(n)` directly (zero `JsStr` alloc).
    #[inline]
    pub fn get_prefix_u32(&self, prefix: &[u16], n: u32) -> Option<&Value> {
        if let Some(packed) = pack_prefix_u32(prefix, n) {
            return self.get_short_ascii(packed);
        }
        let mut buf = [0u16; 24];
        if let Some(total) = fmt_prefix_u32_stack(prefix, n, &mut buf) {
            return self.get_str_slice(&buf[..total]);
        }
        let k = Value::String(JsStr::from_prefix_u32(prefix, n));
        self.get(&k)
    }

    /// Tests presence of `prefix + decimal(n)` directly (zero `JsStr` alloc).
    #[inline]
    pub fn has_prefix_u32(&self, prefix: &[u16], n: u32) -> bool {
        if let Some(packed) = pack_prefix_u32(prefix, n) {
            return self.find_short_ascii(packed).is_some();
        }
        let mut buf = [0u16; 24];
        if let Some(total) = fmt_prefix_u32_stack(prefix, n, &mut buf) {
            return self.has_str_slice(&buf[..total]);
        }
        let k = Value::String(JsStr::from_prefix_u32(prefix, n));
        self.has(&k)
    }

    /// Deletes `prefix + decimal(n)` directly (zero `JsStr` alloc).
    #[inline]
    pub fn delete_prefix_u32(&mut self, prefix: &[u16], n: u32) -> bool {
        if let Some(packed) = pack_prefix_u32(prefix, n) {
            return self.delete_short_ascii(packed);
        }
        let mut buf = [0u16; 24];
        if let Some(total) = fmt_prefix_u32_stack(prefix, n, &mut buf) {
            return self.delete_str_slice(&buf[..total]);
        }
        let k = Value::String(JsStr::from_prefix_u32(prefix, n));
        self.delete(&k)
    }

    /// Inserts `prefix + decimal(n)` if absent (`Set.prototype.add`), zero `JsStr` alloc for short Latin-1 keys.
    #[inline]
    pub fn add_if_absent_prefix_u32(&mut self, prefix: &[u16], n: u32) -> bool {
        if let Some(packed) = pack_prefix_u32(prefix, n) {
            return self.add_if_absent_short_ascii(packed);
        }
        let mut buf = [0u16; 24];
        if let Some(total) = fmt_prefix_u32_stack(prefix, n, &mut buf) {
            return self.add_if_absent_str_slice(&buf[..total]);
        }
        let k = Value::String(JsStr::from_prefix_u32(prefix, n));
        self.add_if_absent(k)
    }

    #[cold]
    #[inline(never)]
    fn insert_fresh_key(&mut self, k: MapKey, v: Value, h: u64, tag: u8) -> bool {
        let cap = self.bucket_cap();
        let mask = cap - 1;
        let mut pos = (h as usize) & mask;
        let mut stride = 0usize;
        let dst = loop {
            let eod = match_empty_or_deleted(&self.ctrl, pos);
            if eod != 0 {
                let idx = (pos + eod.trailing_zeros() as usize) & mask;
                if unsafe { *self.ctrl.get_unchecked(idx) } == CTRL_DELETED {
                    self.tombstones -= 1;
                }
                break idx;
            }
            stride += GROUP_WIDTH;
            pos = (pos + stride) & mask;
        };
        let ei = self.entries.len();
        self.entries.push(MapEntry { key: k, val: v });
        self.set_ctrl(dst, tag);
        unsafe { *self.slots.get_unchecked_mut(dst) = ei as u32 };
        self.buckets_live += 1;
        self.live += 1;
        true
    }

    #[cold]
    #[inline(never)]
    fn insert_fresh(&mut self, k: Value, v: Value, h: u64, tag: u8) -> bool {
        self.insert_fresh_key(MapKey::from_value(k), v, h, tag)
    }

    /// Inserts `k` if absent (for `Set.prototype.add`) in a single probe pass. Returns `true` if newly inserted.
    #[inline]
    pub fn add_if_absent(&mut self, k: Value) -> bool {
        if let Value::String(ref s) = k {
            if s.len() <= 7 {
                if let Some(packed) = pack_short_latin1_u16(s.as_slice()) {
                    return self.add_if_absent_short_ascii(packed);
                }
            }
        } else if let Some(idx) = small_int_key(&k) {
            return self.add_if_absent_small_int(idx);
        }
        let (h, tag) = map_hash_value(&k);
        let cap = self.bucket_cap();
        if cap > 0 {
            let mask = cap - 1;
            let mut pos = (h as usize) & mask;
            let mut stride = 0usize;
            let mut first_del = usize::MAX;
            loop {
                let mut m = match_byte(&self.ctrl, pos, tag);
                while m != 0 {
                    let bit = m.trailing_zeros() as usize;
                    let i = (pos + bit) & mask;
                    let ei = unsafe { *self.slots.get_unchecked(i) } as usize;
                    if unsafe { self.entries.get_unchecked(ei) }.key.eq_value(&k) {
                        return false;
                    }
                    m &= m - 1;
                }
                let empty = match_byte(&self.ctrl, pos, CTRL_EMPTY);
                if empty != 0 {
                    let dst = if first_del != usize::MAX {
                        self.tombstones -= 1;
                        first_del
                    } else {
                        let eod = match_empty_or_deleted(&self.ctrl, pos);
                        let cand = (pos + eod.trailing_zeros() as usize) & mask;
                        if unsafe { *self.ctrl.get_unchecked(cand) } == CTRL_DELETED {
                            self.tombstones -= 1;
                            cand
                        } else {
                            if (self.buckets_live + self.tombstones + 1) * 8 >= cap * 7 {
                                self.rehash(((self.buckets_live + 1) * 8) / 7 + 1);
                                return self.insert_fresh(k, Value::Undefined, h, tag);
                            }
                            cand
                        }
                    };
                    let ei = self.entries.len();
                    self.entries.push(MapEntry { key: MapKey::from_value(k), val: Value::Undefined });
                    self.set_ctrl(dst, tag);
                    unsafe { *self.slots.get_unchecked_mut(dst) = ei as u32 };
                    self.buckets_live += 1;
                    self.live += 1;
                    return true;
                }
                if first_del == usize::MAX {
                    let del = match_empty_or_deleted(&self.ctrl, pos);
                    if del != 0 {
                        first_del = (pos + del.trailing_zeros() as usize) & mask;
                    }
                }
                stride += GROUP_WIDTH;
                pos = (pos + stride) & mask;
            }
        }
        self.rehash(16);
        self.insert_fresh(k, Value::Undefined, h, tag)
    }

    pub fn delete(&mut self, k: &Value) -> bool {
        if let Value::String(s) = k {
            if s.len() <= 7 {
                if let Some(packed) = pack_short_latin1_u16(s.as_slice()) {
                    return self.delete_short_ascii(packed);
                }
            }
        } else if let Some(idx) = small_int_key(k) {
            return self.delete_small_int(idx);
        }
        let cap = self.bucket_cap();
        if cap == 0 {
            return false;
        }
        let (h, tag) = map_hash_value(k);
        let mask = cap - 1;
        let mut pos = (h as usize) & mask;
        let mut stride = 0usize;
        loop {
            let mut m = match_byte(&self.ctrl, pos, tag);
            while m != 0 {
                let bit = m.trailing_zeros() as usize;
                let i = (pos + bit) & mask;
                let ei = unsafe { *self.slots.get_unchecked(i) } as usize;
                if unsafe { self.entries.get_unchecked(ei) }.key.eq_value(k) {
                    unsafe {
                        *self.entries.get_unchecked_mut(ei) = MapEntry { key: MapKey::Empty, val: Value::Undefined };
                    }
                    self.erase_ctrl(i);
                    self.live -= 1;
                    self.maybe_compact_after_delete();
                    return true;
                }
                m &= m - 1;
            }
            if match_byte(&self.ctrl, pos, CTRL_EMPTY) != 0 {
                return false;
            }
            stride += GROUP_WIDTH;
            pos = (pos + stride) & mask;
        }
    }

    /// Empties the map. Open cursors restart at 0, where entries added
    /// later will be, exactly as if they had stood past the old tombstones.
    pub fn clear(&mut self) {
        self.entries = Vec::new();
        self.ctrl.clear();
        self.slots.clear();
        self.buckets_live = 0;
        self.tombstones = 0;
        self.int_bits.clear();
        self.int_slots.clear();
        self.has_bucket_small_ints = false;
        self.prefix_tag = 0;
        self.prefix_slots.clear();
        self.has_bucket_prefix = false;
        self.live = 0;
        for c in self.cursors.iter_mut().filter(|c| **c != CLOSED) {
            *c = 0;
        }
    }

    /// Drops the tombstones; each open cursor moves to the number of live
    /// entries before it, which is the same entry in the new vector.
    #[cold]
    #[inline(never)]
    pub(crate) fn compact(&mut self) {
        let mut write = 0usize;
        let len = self.entries.len();
        let int_len = self.int_slots.len();
        let ptag = self.prefix_tag;
        let pslots_len = self.prefix_slots.len();
        if self.cursors.is_empty() {
            let ptr = self.entries.as_mut_ptr();
            let int_ptr = self.int_slots.as_mut_ptr();
            let pslots_ptr = self.prefix_slots.as_mut_ptr();
            for read in 0..len {
                // SAFETY: `read < len == self.entries.len()`; tombstones always hold
                // `MapKey::Empty` + `Value::Undefined` (no Drop needed), and each live entry
                // is moved at most once from `read >= write` to `write`.
                unsafe {
                    let src = ptr.add(read);
                    if !(*src).key.is_empty() {
                        if write != read {
                            std::ptr::copy_nonoverlapping(src, ptr.add(write), 1);
                            match (*ptr.add(write)).key {
                                MapKey::Int(k) if (k as usize) < int_len => {
                                    *int_ptr.add(k as usize) = (write + 1) as u32;
                                }
                                MapKey::PrefixU32(p) if ptag != 0 && (p >> 32) as u32 == ptag => {
                                    let ku = p as u32 as usize;
                                    if ku < pslots_len {
                                        *pslots_ptr.add(ku) = (write + 1) as u32;
                                    }
                                }
                                MapKey::ShortAscii(p) if ptag != 0 && pslots_len > 0 => {
                                    if let Some(ku) = match_prefix_packed(ptag, p) {
                                        if ku < pslots_len {
                                            *pslots_ptr.add(ku) = (write + 1) as u32;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        write += 1;
                    }
                }
            }
            // SAFETY: `0..write` holds all live entries; `write..len` holds only moved-from
            // slots or empty `Undefined` tombstones requiring no Drop.
            unsafe { self.entries.set_len(write) };
        } else {
            let mut open: Vec<usize> = (0..self.cursors.len()).filter(|&c| self.cursors[c] != CLOSED).collect();
            open.sort_by_key(|&c| self.cursors[c]);
            let mut next = 0usize;
            for read in 0..len {
                while next < open.len() && self.cursors[open[next]] <= read {
                    self.cursors[open[next]] = write;
                    next += 1;
                }
                if !self.entries[read].key.is_empty() {
                    if write != read {
                        self.entries.swap(write, read);
                    }
                    write += 1;
                }
            }
            for &c in &open[next..] {
                self.cursors[c] = write;
            }
            self.entries.truncate(write);
            if int_len > 0 {
                for (new_ei, e) in self.entries.iter().enumerate() {
                    if let MapKey::Int(k) = e.key {
                        let ku = k as usize;
                        if ku < int_len {
                            unsafe { *self.int_slots.get_unchecked_mut(ku) = (new_ei + 1) as u32 };
                        }
                    }
                }
            }
            if ptag != 0 && pslots_len > 0 {
                for (new_ei, e) in self.entries.iter().enumerate() {
                    match e.key {
                        MapKey::PrefixU32(p) if (p >> 32) as u32 == ptag => {
                            let ku = p as u32 as usize;
                            if ku < pslots_len {
                                unsafe { *self.prefix_slots.get_unchecked_mut(ku) = (new_ei + 1) as u32 };
                            }
                        }
                        MapKey::ShortAscii(p) => {
                            if let Some(ku) = match_prefix_packed(ptag, p) {
                                if ku < pslots_len {
                                    unsafe { *self.prefix_slots.get_unchecked_mut(ku) = (new_ei + 1) as u32 };
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        if self.entries.capacity() > write.saturating_mul(8).max(64) {
            self.entries.shrink_to(write.saturating_mul(2).max(64));
        }
        if self.live == 0 {
            self.ctrl.clear();
            self.slots.clear();
            self.buckets_live = 0;
            self.tombstones = 0;
            self.int_bits.clear();
            self.int_slots.clear();
            self.has_bucket_small_ints = false;
            self.prefix_tag = 0;
            self.prefix_slots.clear();
            self.has_bucket_prefix = false;
        } else if self.buckets_live == 0 {
            self.ctrl.clear();
            self.slots.clear();
            self.tombstones = 0;
        } else {
            let min_cap = ((self.buckets_live * 8) / 7 + 1).max(16).next_power_of_two();
            let cur_cap = self.bucket_cap();
            let target = if cur_cap >= min_cap && cur_cap <= min_cap * 4 {
                cur_cap
            } else {
                min_cap
            };
            self.rehash(target);
        }
    }

    /// A new cursor at the first entry.
    pub fn open_cursor(&mut self) -> usize {
        match self.free_cursors.pop() {
            Some(c) => {
                self.cursors[c] = 0;
                c
            }
            None => {
                self.cursors.push(0);
                self.cursors.len() - 1
            }
        }
    }
    pub fn close_cursor(&mut self, c: usize) {
        if self.cursors.get(c).is_some_and(|&p| p != CLOSED) {
            self.cursors[c] = CLOSED;
            self.free_cursors.push(c);
            if self.free_cursors.len() == self.cursors.len() {
                self.cursors.clear();
                self.free_cursors.clear();
                if self.entries.len() > 64 && self.entries.len() > self.live.saturating_mul(4) {
                    self.compact();
                }
            }
        }
    }
    /// The next live entry at or after cursor `c`, advancing the cursor past it.
    pub fn next_entry(&mut self, c: usize) -> Option<(Value, Value)> {
        let mut pos = *self.cursors.get(c).filter(|&&p| p != CLOSED)?;
        while pos < self.entries.len() {
            pos += 1;
            let entry = &self.entries[pos - 1];
            if !entry.key.is_empty() {
                let e = (entry.key.to_value(), entry.val.clone());
                self.cursors[c] = pos;
                return Some(e);
            }
        }
        self.cursors[c] = pos;
        None
    }
    /// The next live key at or after cursor `c` (avoids cloning the value).
    pub fn next_key(&mut self, c: usize) -> Option<Value> {
        let mut pos = *self.cursors.get(c).filter(|&&p| p != CLOSED)?;
        while pos < self.entries.len() {
            pos += 1;
            let entry = &self.entries[pos - 1];
            if !entry.key.is_empty() {
                let k = entry.key.to_value();
                self.cursors[c] = pos;
                return Some(k);
            }
        }
        self.cursors[c] = pos;
        None
    }
    /// The next live value at or after cursor `c` (avoids cloning the key).
    pub fn next_value(&mut self, c: usize) -> Option<Value> {
        let mut pos = *self.cursors.get(c).filter(|&&p| p != CLOSED)?;
        while pos < self.entries.len() {
            pos += 1;
            let entry = &self.entries[pos - 1];
            if !entry.key.is_empty() {
                let v = entry.val.clone();
                self.cursors[c] = pos;
                return Some(v);
            }
        }
        self.cursors[c] = pos;
        None
    }
    #[cfg(test)]
    pub(crate) fn open_cursors(&self) -> usize {
        self.cursors.len() - self.free_cursors.len()
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum PromiseState {
    Pending,
    Fulfilled,
    Rejected,
}

#[derive(Clone)]
pub enum Handler {
    /// A JS callback (or undefined for pass-through), settling `cap` with its result.
    Js(Value),
    /// Resume a suspended async function / async generator.
    Resume(ObjId),
    /// Internal continuation: native fn pointer with a captured value.
    Native(NativeFnPtr, Value),
}

#[derive(Clone)]
pub struct Reaction {
    pub handler: Handler,
    /// Promise to settle with the handler's result (resolve functions are implicit).
    pub cap: Option<Capability>,
    pub is_reject: bool,
}

#[derive(Clone)]
pub struct Capability {
    pub promise: Value,
    pub resolve: Value,
    pub reject: Value,
}

#[derive(Clone)]
pub struct PromiseData {
    pub state: PromiseState,
    pub value: Value,
    pub reactions: Vec<Reaction>,
    pub handled: bool,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum GenState {
    SuspendedStart,
    SuspendedYield,
    Running,
    /// Async only: suspended in an `await`.
    Awaiting,
    Done,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum GenKind {
    Sync,
    AsyncFn,
    AsyncGen,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ResumeMode {
    Next,
    Throw,
    Return,
}

#[derive(Clone)]
pub struct AsyncGenRequest {
    pub mode: ResumeMode,
    pub value: Value,
    pub promise: ObjId,
}

pub struct GenData {
    pub state: GenState,
    pub kind: GenKind,
    pub frame: Option<Box<SuspendedFrame>>,
    pub resume: Option<(ResumeMode, Value)>,
    /// Result promise of an async function.
    pub promise: Option<ObjId>,
    pub queue: VecDeque<AsyncGenRequest>,
}

#[derive(Clone)]
pub struct IterRecord {
    pub iter: Value,
    pub next: Value,
    pub done: bool,
    /// Fast path: plain array being iterated by the built-in iterator.
    pub array: Option<(ObjId, u32)>,
}

#[derive(Clone)]
pub struct ForInData {
    pub obj: ObjId,
    pub keys: Vec<PropKey>,
    pub pos: usize,
}

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum IterKind {
    Keys,
    Values,
    Entries,
}

#[derive(Clone)]
pub enum IterState {
    Array { obj: Value, idx: u32, kind: IterKind, done: bool },
    String { s: JsStr, pos: usize },
    /// `cursor` is the iterator's cursor in the collection's `MapData`
    /// (closed once `done`).
    Map { obj: ObjId, cursor: usize, kind: IterKind, done: bool },
    Set { obj: ObjId, cursor: usize, kind: IterKind, done: bool },
    RegExp { re: Value, s: JsStr, global: bool, unicode: bool, done: bool },
    /// Async-from-sync iterator wrapper etc.
    Wrap { rec: ObjId },
    /// Iterator helper (`map`, `filter`, `take`, `drop`, `flatMap`).
    Helper(HelperState),
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum HelperKind {
    Map,
    Filter,
    Take,
    Drop,
    FlatMap,
    /// `chunks(size)`: `remaining` holds the size.
    Chunks,
    /// `windows(size, undersized)`: `remaining` holds the size, `partial` the mode.
    Windows { partial: bool },
}

#[derive(Clone)]
pub struct HelperState {
    pub kind: HelperKind,
    /// Iterator record of the underlying iterator.
    pub rec: ObjId,
    /// The callback (undefined for take/drop).
    pub f: Value,
    pub counter: f64,
    /// take/drop: how many are left to yield / skip.
    pub remaining: f64,
    /// flatMap: record of the inner iterator being drained.
    pub inner: Option<ObjId>,
    /// chunks/windows: the values collected so far.
    pub buf: Vec<Value>,
    pub running: bool,
    pub done: bool,
}

#[derive(Clone)]
pub struct RegExpData {
    pub source: JsStr,
    pub flags: JsStr,
    pub re: Rc<crate::regex::Regex>,
    pub f: crate::regex::Flags,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum TaKind {
    I8,
    U8,
    U8C,
    I16,
    U16,
    I32,
    U32,
    F16,
    F32,
    F64,
    I64,
    U64,
}

#[derive(Clone)]
pub struct TypedArrayData {
    pub kind: TaKind,
    pub buffer: ObjId,
    pub offset: usize,
    /// Length in elements (bytes for a DataView); ignored when `tracking`.
    pub len: usize,
    /// Length-tracking view on a resizable buffer: the view extends to the
    /// end of the buffer, whatever its current size.
    pub tracking: bool,
}

/// The parameter map of a mapped arguments object: index `i` aliases slot
/// `slots[i]` of the function environment while it is `Some`.
#[derive(Clone)]
pub struct ArgsMap {
    pub env: EnvId,
    pub slots: Vec<Option<u16>>,
}

/// An ArrayBuffer's data block, or a SharedArrayBuffer's.
///
/// A SharedArrayBuffer's bytes are a [`SharedMemory`] that agents on other
/// threads hold too: `bytes` is then empty (so the JIT's inline paths,
/// which bounds-check against `bytes`, always leave shared buffers to the
/// general path) and every access goes through the block's atomics. Read
/// and write through the methods here, which handle both.
///
/// [`SharedMemory`]: slop_shmem::SharedMemory
#[derive(Clone)]
pub struct BufferData {
    pub bytes: Vec<u8>,
    /// `Some(max)` for a resizable (or growable shared) buffer.
    pub max: Option<usize>,
    pub detached: bool,
    /// The bytes are the host's (a WebAssembly memory): they do not count
    /// towards the script's memory limit.
    pub host_owned: bool,
    /// A SharedArrayBuffer's Shared Data Block.
    pub shared: Option<std::sync::Arc<slop_shmem::SharedMemory>>,
    /// The byte length of a fixed-length SharedArrayBuffer (its block may
    /// be longer: a WebAssembly memory that has grown since). A growable
    /// one's length is the block's.
    pub shared_len: usize,
}

impl BufferData {
    pub fn new(bytes: Vec<u8>, max: Option<usize>, host_owned: bool) -> BufferData {
        BufferData { bytes, max, detached: false, host_owned, shared: None, shared_len: 0 }
    }
    /// A SharedArrayBuffer over `mem`: of fixed length `len`, or growable
    /// (its length then follows the block's) when `len` is `None`.
    pub fn new_shared(mem: std::sync::Arc<slop_shmem::SharedMemory>, len: Option<usize>) -> BufferData {
        let max = if len.is_none() { mem.max() } else { None };
        BufferData { bytes: Vec::new(), max, detached: false, host_owned: true, shared_len: len.unwrap_or(0), shared: Some(mem) }
    }
    #[inline]
    pub fn is_shared(&self) -> bool {
        self.shared.is_some()
    }
    /// The byte length now.
    #[inline]
    pub fn len(&self) -> usize {
        match &self.shared {
            None => self.bytes.len(),
            Some(m) if self.max.is_some() => m.len(),
            Some(_) => self.shared_len,
        }
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    #[inline]
    fn in_bounds(&self, off: usize, n: usize) -> bool {
        off.checked_add(n).is_some_and(|e| e <= self.len())
    }
    /// Copies `out.len()` bytes from `off`; false (nothing read) when out of bounds.
    #[inline]
    pub fn read(&self, off: usize, out: &mut [u8]) -> bool {
        if !self.in_bounds(off, out.len()) {
            return false;
        }
        match &self.shared {
            None => {
                out.copy_from_slice(&self.bytes[off..off + out.len()]);
                true
            }
            Some(m) => m.read(off, out),
        }
    }
    /// The bytes `[off, off + n)`, `None` when out of bounds.
    pub fn read_vec(&self, off: usize, n: usize) -> Option<Vec<u8>> {
        if !self.in_bounds(off, n) {
            return None;
        }
        match &self.shared {
            None => Some(self.bytes[off..off + n].to_vec()),
            Some(m) => m.read_vec(off, n),
        }
    }
    /// Writes `data` at `off`; false (nothing written) when out of bounds.
    #[inline]
    pub fn write(&mut self, off: usize, data: &[u8]) -> bool {
        if !self.in_bounds(off, data.len()) {
            return false;
        }
        match &self.shared {
            None => {
                self.bytes[off..off + data.len()].copy_from_slice(data);
                true
            }
            Some(m) => m.write(off, data),
        }
    }
    /// Copies `n` bytes from `from` to `to` (overlap allowed).
    pub fn copy_within(&mut self, from: usize, to: usize, n: usize) -> bool {
        if !self.in_bounds(from, n) || !self.in_bounds(to, n) {
            return false;
        }
        match &self.shared {
            None => {
                self.bytes.copy_within(from..from + n, to);
                true
            }
            Some(m) => m.copy_within(from, to, n),
        }
    }
    /// The bytes of an unshared buffer, `None` for a shared one.
    pub fn local(&self) -> Option<&[u8]> {
        if self.shared.is_some() { None } else { Some(&self.bytes) }
    }
}

#[derive(Clone)]
pub struct ProxyData {
    pub target: Option<ObjId>,
    pub handler: Option<ObjId>,
    pub callable: bool,
    pub constructor: bool,
}

#[repr(u8)]
pub enum Kind {
    Ordinary,
    Array(ArrayData),
    Closure(Closure),
    Native(Box<Native>),
    Bound(Box<Bound>),
    /// [[ErrorData]]; holds the stack trace string `Error.prototype.stack` returns.
    Error(Option<JsStr>),
    Boolean(bool),
    Number(f64),
    /// BigInt wrapper object.
    BigInt(std::rc::Rc<crate::bigint::BigInt>),
    String(JsStr),
    Symbol(Symbol),
    Date(f64),
    RegExp(Box<RegExpData>),
    Map(Box<MapData>),
    Set(Box<MapData>),
    WeakMap(Box<MapData>),
    WeakSet(Box<MapData>),
    /// A WeakRef: its target, or undefined once collected.
    WeakRef(Value),
    Promise(Box<PromiseData>),
    Generator(Box<GenData>),
    /// An arguments object; `Some` for a sloppy-mode mapped one (§10.4.4).
    Arguments(Option<Box<ArgsMap>>),
    IterRecord(Box<IterRecord>),
    ForIn(Box<ForInData>),
    Iter(Box<IterState>),
    ArrayBuffer(Box<BufferData>),
    TypedArray(Box<TypedArrayData>),
    DataView(Box<TypedArrayData>),
    Proxy(Box<ProxyData>),
    /// The resources of a statement list with `using` declarations (never
    /// visible to scripts).
    DisposeCapability(Box<DisposeData>),
}

/// A DisposableResource record (explicit resource management).
#[derive(Clone)]
pub struct DisposeResource {
    pub value: Value,
    /// `None` for `await using x = null` (only forces an await).
    pub method: Option<Value>,
    /// Disposed with an await of the method's result.
    pub is_async: bool,
    /// An `await using` resource without Symbol.asyncDispose: its
    /// Symbol.dispose result is ignored and `undefined` is awaited instead.
    pub sync_fallback: bool,
}

/// A DisposeCapability record plus the state of an in-progress disposal.
#[derive(Clone, Default)]
pub struct DisposeData {
    pub resources: Vec<DisposeResource>,
    /// The pending throw completion: the body's exception and/or disposal errors.
    pub error: Option<Value>,
    pub needs_await: bool,
    pub has_awaited: bool,
}

impl Kind {
    /// Deep-clones a heap object's `Kind` for `Heap::clone_snapshot`, giving
    /// every `Closure` a fresh `FuncProto` (empty ICs, zero hotness, uncompiled JIT)
    /// so cloned runtimes share zero mutable interior state.
    pub fn clone_snapshot(&self) -> Kind {
        match self {
            Kind::Ordinary => Kind::Ordinary,
            Kind::Array(a) => Kind::Array(a.clone()),
            Kind::Closure(c) => Kind::Closure(Closure {
                proto: c.proto.clone_fresh(),
                env: c.env,
                captured: c.captured.clone(),
                extra: c.extra.clone(),
                lazy_proto: c.lazy_proto,
                lazy_fn_props: c.lazy_fn_props,
                realm: c.realm,
            }),
            Kind::Native(n) => Kind::Native(n.clone()),
            Kind::Bound(b) => Kind::Bound(b.clone()),
            Kind::Error(e) => Kind::Error(e.clone()),
            Kind::Boolean(b) => Kind::Boolean(*b),
            Kind::Number(n) => Kind::Number(*n),
            Kind::BigInt(b) => Kind::BigInt(b.clone()),
            Kind::String(s) => Kind::String(s.clone()),
            Kind::Symbol(s) => Kind::Symbol(*s),
            Kind::Date(d) => Kind::Date(*d),
            Kind::RegExp(r) => Kind::RegExp(r.clone()),
            Kind::Map(m) => Kind::Map(m.clone()),
            Kind::Set(m) => Kind::Set(m.clone()),
            Kind::WeakMap(m) => Kind::WeakMap(m.clone()),
            Kind::WeakSet(m) => Kind::WeakSet(m.clone()),
            Kind::WeakRef(v) => Kind::WeakRef(v.clone()),
            Kind::Promise(p) => Kind::Promise(p.clone()),
            Kind::Generator(g) => {
                debug_assert!(g.frame.is_none(), "suspended generator in runtime snapshot");
                Kind::Generator(Box::new(GenData {
                    state: g.state,
                    kind: g.kind,
                    frame: None,
                    resume: g.resume.clone(),
                    promise: g.promise,
                    queue: g.queue.clone(),
                }))
            }
            Kind::Arguments(a) => Kind::Arguments(a.clone()),
            Kind::IterRecord(i) => Kind::IterRecord(i.clone()),
            Kind::ForIn(f) => Kind::ForIn(f.clone()),
            Kind::Iter(i) => Kind::Iter(i.clone()),
            Kind::ArrayBuffer(b) => Kind::ArrayBuffer(b.clone()),
            Kind::TypedArray(t) => Kind::TypedArray(t.clone()),
            Kind::DataView(t) => Kind::DataView(t.clone()),
            Kind::Proxy(p) => Kind::Proxy(p.clone()),
            Kind::DisposeCapability(d) => Kind::DisposeCapability(d.clone()),
        }
    }
}

pub struct Object {
    pub proto: Option<ObjId>,
    pub props: PropMap,
    pub kind: Kind,
    pub extensible: bool,
    pub marked: bool,
    pub free: bool,
    pub has_host_hooks: bool,
    pub is_proto: bool,
    pub host: Option<Box<HostData>>,
}

impl Object {
    pub fn new(proto: Option<ObjId>, kind: Kind) -> Object {
        Object {
            proto,
            props: PropMap::default(),
            kind,
            extensible: true,
            marked: false,
            free: false,
            has_host_hooks: false,
            is_proto: false,
            host: None,
        }
    }
    pub fn is_callable(&self) -> bool {
        match &self.kind {
            Kind::Closure(_) | Kind::Native(_) | Kind::Bound(_) => true,
            Kind::Proxy(p) => p.callable,
            _ => false,
        }
    }
}

#[derive(Clone)]
pub struct Env {
    pub parent: Option<EnvId>,
    /// Inline storage for 1-slot environments (avoids heap `Vec` allocation for `for (let ...)` / 1-var closures).
    pub inline: Option<Value>,
    /// `None` = uninitialised (temporal dead zone for lexical bindings).
    /// Empty when `inline_one` is true.
    pub slots: Vec<Option<Value>>,
    pub with_obj: Option<ObjId>,
    /// Dynamic deletable bindings created by sloppy direct `eval` in this environment.
    pub eval_vars: Option<Box<Vec<(crate::value::Atom, Value)>>>,
    pub inline_one: bool,
    pub marked: bool,
    pub free: bool,
}

impl Env {
    #[inline(always)]
    pub fn slots_slice(&self) -> &[Option<Value>] {
        if self.inline_one {
            std::slice::from_ref(&self.inline)
        } else {
            &self.slots
        }
    }
    #[inline(always)]
    pub fn slots_slice_mut(&mut self) -> &mut [Option<Value>] {
        if self.inline_one {
            std::slice::from_mut(&mut self.inline)
        } else {
            &mut self.slots
        }
    }
    #[inline(always)]
    pub fn slot(&self, idx: usize) -> Option<&Option<Value>> {
        if self.inline_one {
            if idx == 0 { Some(&self.inline) } else { None }
        } else {
            self.slots.get(idx)
        }
    }
    #[inline(always)]
    pub fn slot_mut(&mut self, idx: usize) -> Option<&mut Option<Value>> {
        if self.inline_one {
            if idx == 0 { Some(&mut self.inline) } else { None }
        } else {
            self.slots.get_mut(idx)
        }
    }
}

pub const MEGA_IC_SIZE: usize = 1024;
pub const MEGA_IC_MASK: usize = MEGA_IC_SIZE - 1;

#[derive(Default, Clone)]
pub struct MegaIcEntry {
    pub shape: usize,
    pub atom: u32,
    pub slot: u32,
    /// Keeps the cached shape alive until the next GC so `shape` address cannot be reused.
    pub keep: Option<Rc<Shape>>,
}

#[inline(always)]
pub fn mega_ic_index(shape: usize, atom: u32) -> usize {
    let h = (shape >> 3).wrapping_mul(0x9E37_79B9_7F4A_7C15usize) ^ (atom as usize).wrapping_mul(0x517C_C1B7_2722_0A95usize);
    (h ^ (h >> 16)) & MEGA_IC_MASK
}

pub const PROTO_MEGA_IC_SIZE: usize = 1024;
pub const PROTO_MEGA_IC_MASK: usize = PROTO_MEGA_IC_SIZE - 1;

#[derive(Default, Clone)]
pub struct ProtoMegaIcEntry {
    pub receiver_shape: usize,
    pub receiver_proto: u32,
    pub atom: u32,
    pub holder: u32,
    pub slot: u32,
    pub epoch: u64,
    /// Keeps the receiver's cached shape alive until the next GC so `receiver_shape`
    /// address cannot be reused.
    pub keep: Option<Rc<Shape>>,
}

#[inline(always)]
pub fn proto_mega_ic_index(receiver_shape: usize, receiver_proto: u32, atom: u32) -> usize {
    let h = (receiver_shape >> 3).wrapping_mul(0x9E37_79B9_7F4A_7C15usize)
        ^ (receiver_proto as usize).wrapping_mul(0xBF58_476D_1CE4_E5B9usize)
        ^ (atom as usize).wrapping_mul(0x517C_C1B7_2722_0A95usize);
    (h ^ (h >> 16)) & PROTO_MEGA_IC_MASK
}

thread_local! {
    /// 4-slot thread-local pool of recycled large dense array backing buffers (`4096..=262_144` slots)
    /// mirroring `STR_LARGE_VEC` so repeated large `arr.push` loops recycle warm OS pages across GC
    /// sweeps and `Runtime` lifetimes without `mmap`/`munmap` page faults.
    static ARRAY_ELEMS_POOL: std::cell::UnsafeCell<Vec<Vec<Option<Value>>>> = const { std::cell::UnsafeCell::new(Vec::new()) };
    /// Thread-local pool of empty `PropSlab` chunks retained across `Runtime` lifetimes
    /// so `Heap::clone_snapshot` and JSON/object allocation reuse warm OS pages.
    static PROP_SLAB_POOL: std::cell::UnsafeCell<Vec<PropSlab>> = const { std::cell::UnsafeCell::new(Vec::new()) };
    /// 1-slot thread-local pool for `Heap::objects` backing vector (`cap <= 32_768`)
    /// so `Heap::clone_snapshot` reuses warm pages across `Runtime::new()` calls.
    static OBJ_VEC_POOL: std::cell::UnsafeCell<Option<Vec<Object>>> = const { std::cell::UnsafeCell::new(None) };
}

#[inline]
fn take_prop_slab() -> Option<PropSlab> {
    PROP_SLAB_POOL
        .try_with(|c| {
            // SAFETY: thread-local leaf pop; cannot re-enter.
            unsafe { (&mut *c.get()).pop() }
        })
        .ok()
        .flatten()
}

#[inline]
fn recycle_prop_slab(mut slab: PropSlab) {
    slab.used = 0;
    let mut overflow: Option<PropSlab> = None;
    let _ = PROP_SLAB_POOL.try_with(|c| {
        // SAFETY: thread-local leaf push; `overflow` drops outside borrow.
        let pool = unsafe { &mut *c.get() };
        if pool.len() < 16 {
            pool.push(slab);
        } else {
            overflow = Some(slab);
        }
    });
    drop(overflow);
}

#[inline]
fn take_obj_vec(min_cap: usize) -> Vec<Object> {
    if let Ok(Some(mut v)) = OBJ_VEC_POOL.try_with(|c| unsafe { (&mut *c.get()).take() }) {
        v.clear();
        if v.capacity() < min_cap {
            v.reserve(min_cap - v.len());
        }
        return v;
    }
    Vec::with_capacity(min_cap)
}

#[inline]
fn recycle_obj_vec(mut v: Vec<Object>) {
    v.clear();
    if v.capacity() < 1024 || v.capacity() > 32_768 {
        return;
    }
    let mut evicted: Option<Vec<Object>> = None;
    let _ = OBJ_VEC_POOL.try_with(|c| {
        // SAFETY: thread-local leaf store; `evicted` drops outside borrow.
        let slot = unsafe { &mut *c.get() };
        evicted = slot.replace(v);
    });
    drop(evicted);
}

/// Returns a large dense array backing buffer (`4096..=262_144` slots) to the 4-slot thread-local pool.
#[inline]
pub fn recycle_large_array_elems(mut buf: Vec<Option<Value>>) {
    let cap = buf.capacity();
    if !(4096..=262_144).contains(&cap) {
        return;
    }
    buf.clear();
    let mut evicted: Option<Vec<Option<Value>>> = None;
    let _ = ARRAY_ELEMS_POOL.try_with(|c| {
        // SAFETY: thread-local leaf operation; `evicted` drops outside the borrow.
        let pool = unsafe { &mut *c.get() };
        if pool.len() < 4 {
            pool.push(buf);
        } else if let Some((min_i, min_cap)) = pool.iter().enumerate().map(|(i, v)| (i, v.capacity())).min_by_key(|&(_, cap)| cap) {
            if cap > min_cap {
                evicted = Some(std::mem::replace(&mut pool[min_i], buf));
            } else {
                evicted = Some(buf);
            }
        } else {
            evicted = Some(buf);
        }
    });
    drop(evicted);
}

/// Pops the largest recycled dense array backing buffer with `capacity() > min_cap`, if any.
#[inline]
pub fn take_large_array_elems(min_cap: usize) -> Option<Vec<Option<Value>>> {
    ARRAY_ELEMS_POOL
        .try_with(|c| {
            // SAFETY: thread-local leaf pop; cannot re-enter.
            let pool = unsafe { &mut *c.get() };
            let best = pool
                .iter()
                .enumerate()
                .filter(|(_, v)| v.capacity() > min_cap)
                .max_by_key(|(_, v)| v.capacity())
                .map(|(i, _)| i);
            best.map(|i| pool.swap_remove(i))
        })
        .ok()
        .flatten()
}

pub struct Heap {
    pub objects: Vec<Object>,
    pub free_objects: Vec<u32>,
    /// Recycled small dense array backing vectors kept across GC sweeps.
    pub free_array_elems: Vec<Vec<Option<Value>>>,
    /// Recycled small shaped `PropMap::vals` buffers from truncated dead objects.
    pub free_prop_vecs: Vec<Vec<Prop>>,
    /// Bump-allocated slabs backing slab-mode `PropVec`s (must be dropped AFTER `objects`).
    pub(crate) prop_slabs: Vec<Option<PropSlab>>,
    pub(crate) active_prop_slab: Option<usize>,
    pub(crate) free_prop_slabs: Vec<usize>,
    /// Hot pool of empty `PropSlab` chunks retained across GCs to avoid OS unmap/demand-zero faults.
    pub(crate) recycled_prop_slabs: Vec<PropSlab>,
    pub envs: Vec<Env>,
    pub free_envs: Vec<u32>,
    /// Contiguous VM operand + in-place argument stack across all active frames.
    pub val_stack: Vec<Value>,
    /// Contiguous VM register stack across all active frames.
    pub reg_stack: Vec<Option<Value>>,
    /// Contiguous VM exception handler stack across all active frames.
    pub handler_stack: Vec<HandlerRec>,
    /// Direct-mapped megamorphic own-property cache, lazily allocated and cleared on GC.
    pub mega_ic: Vec<MegaIcEntry>,
    /// Direct-mapped megamorphic prototype-chain property cache, lazily allocated and cleared on GC.
    pub proto_mega_ic: Vec<ProtoMegaIcEntry>,
    /// Monotonic invalidation epoch for `proto_mega_ic` (never 0).
    /// Bumped on any structural mutation of an `is_proto` object, any prototype change, or GC sweep.
    pub proto_epoch: u64,
    /// Prototypes (`ObjId` indexes, zero-extended; `u64::MAX`: empty) from which a lookup of
    /// `length` was seen to reach `%TypedArray%.prototype`'s getter, all at `proto_epoch`
    /// `ta_len_epoch`. While the epoch is unchanged, a typed array with no own properties and
    /// one of these prototypes has the intrinsic `length`; the JIT's inline `typedArray.length`
    /// checks exactly that (`Runtime::note_typed_length_proto`,
    /// `jit::baseline::emit_ta_length_guard`). Four, so code that mixes element types does not
    /// keep evicting them.
    pub ta_len_protos: [std::cell::Cell<u64>; 4],
    pub ta_len_epoch: std::cell::Cell<u64>,
    pub ta_len_next: std::cell::Cell<u8>,
    /// An ordinary prototype object (`ObjId` index; `u32::MAX`: none) seen to have no index
    /// keys at `proto_epoch` `no_index_epoch`; adding a key to a prototype bumps the epoch.
    /// Saves `builtins::array::proto_has_indices` a scan of `Object.prototype` on every `push`.
    pub no_index_proto: std::cell::Cell<u32>,
    pub no_index_epoch: std::cell::Cell<u64>,
    pub allocated: usize,
    pub threshold: usize,
    /// Approximate bytes allocated since the last collection.
    pub bytes: usize,
}

impl Default for Heap {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Heap {
    fn drop(&mut self) {
        // Recycle any large dense array buffers before dropping objects so warm OS pages
        // survive across `Runtime` lifetimes in the thread-local pool.
        for o in &mut self.objects {
            if !o.free {
                if let Kind::Array(a) = &mut o.kind {
                    let cap = a.elems.capacity();
                    if (4096..=262_144).contains(&cap) {
                        recycle_large_array_elems(std::mem::take(&mut a.elems));
                    }
                }
            }
        }
        // Drop every `Object` (and its live `Prop` elements inside slabs) before freeing/recycling slabs.
        let objs = std::mem::take(&mut self.objects);
        recycle_obj_vec(objs);
        self.free_prop_vecs.clear();
        for s in self.prop_slabs.drain(..).flatten() {
            recycle_prop_slab(s);
        }
        for s in self.recycled_prop_slabs.drain(..) {
            recycle_prop_slab(s);
        }
    }
}

impl Heap {
    pub fn new() -> Heap {
        // Slot 0 is a permanent dummy so that a stale handle can never index out of bounds.
        let mut dummy = Object::new(None, Kind::Ordinary);
        dummy.extensible = false;
        let mut objects = Vec::with_capacity(2048);
        objects.push(dummy);
        Heap {
            objects,
            free_objects: Vec::new(),
            free_array_elems: Vec::new(),
            free_prop_vecs: Vec::new(),
            prop_slabs: Vec::new(),
            active_prop_slab: None,
            free_prop_slabs: Vec::new(),
            recycled_prop_slabs: Vec::new(),
            envs: Vec::new(),
            free_envs: Vec::new(),
            val_stack: Vec::with_capacity(256),
            reg_stack: Vec::with_capacity(256),
            handler_stack: Vec::with_capacity(32),
            mega_ic: Vec::new(),
            proto_mega_ic: Vec::new(),
            proto_epoch: 1,
            ta_len_protos: std::array::from_fn(|_| std::cell::Cell::new(u64::MAX)),
            ta_len_epoch: std::cell::Cell::new(0),
            ta_len_next: std::cell::Cell::new(0),
            no_index_proto: std::cell::Cell::new(u32::MAX),
            no_index_epoch: std::cell::Cell::new(0),
            allocated: 0,
            threshold: 20_000,
            bytes: 0,
        }
    }

    /// Deep-clones a post-prelude template `Heap` into a completely isolated `Heap`.
    /// Shaped property arrays are bump-allocated into fresh `PropSlab`s (zero per-object
    /// `malloc`), dictionary-mode maps get fresh globally-unique `Dict::token`s, and
    /// `Closure`s get fresh `FuncProto`s with empty inline caches and uncompiled JIT state.
    pub fn clone_snapshot(&self) -> Heap {
        let mut dst = Heap {
            objects: take_obj_vec(self.objects.len() + 128),
            free_objects: self.free_objects.clone(),
            free_array_elems: Vec::new(),
            free_prop_vecs: Vec::new(),
            prop_slabs: Vec::new(),
            active_prop_slab: None,
            free_prop_slabs: Vec::new(),
            recycled_prop_slabs: Vec::new(),
            envs: self
                .envs
                .iter()
                .map(|e| Env {
                    parent: e.parent,
                    inline: e.inline.clone(),
                    slots: e.slots.clone(),
                    with_obj: e.with_obj,
                    eval_vars: e.eval_vars.clone(),
                    inline_one: e.inline_one,
                    marked: false,
                    free: e.free,
                })
                .collect(),
            free_envs: self.free_envs.clone(),
            val_stack: Vec::with_capacity(256),
            reg_stack: Vec::with_capacity(256),
            handler_stack: Vec::with_capacity(32),
            mega_ic: Vec::new(),
            proto_mega_ic: Vec::new(),
            proto_epoch: 1,
            ta_len_protos: std::array::from_fn(|_| std::cell::Cell::new(u64::MAX)),
            ta_len_epoch: std::cell::Cell::new(0),
            ta_len_next: std::cell::Cell::new(0),
            no_index_proto: std::cell::Cell::new(u32::MAX),
            no_index_epoch: std::cell::Cell::new(0),
            allocated: self.allocated,
            threshold: self.threshold,
            bytes: self.bytes,
        };
        for obj in &self.objects {
            if obj.free {
                dst.objects.push(Object {
                    proto: None,
                    props: PropMap::default(),
                    kind: Kind::Ordinary,
                    extensible: true,
                    marked: false,
                    free: true,
                    has_host_hooks: false,
                    is_proto: false,
                    host: None,
                });
                continue;
            }
            let props = match &obj.props.dict {
                Some(d) => PropMap {
                    shape: None,
                    vals: PropVec::new(),
                    dict: Some(Box::new(d.clone_fresh())),
                },
                None => {
                    let src_vals = obj.props.vals.as_slice();
                    let n = src_vals.len();
                    let vals = if n == 0 {
                        PropVec::new()
                    } else if n <= SHAPED_MAX {
                        let (dp, sid) = dst.alloc_prop_slice(n);
                        // SAFETY: `alloc_prop_slice(n)` returned `n` uninitialized slots in `dst.prop_slabs[sid]`.
                        unsafe {
                            for (k, p) in src_vals.iter().enumerate() {
                                dp.add(k).write(p.clone());
                            }
                            PropVec::from_slab(dp, n, n, sid)
                        }
                    } else {
                        PropVec::from_vec(src_vals.to_vec())
                    };
                    PropMap { shape: obj.props.shape.clone(), vals, dict: None }
                }
            };
            debug_assert!(obj.host.is_none(), "host data in runtime snapshot");
            dst.objects.push(Object {
                proto: obj.proto,
                props,
                kind: obj.kind.clone_snapshot(),
                extensible: obj.extensible,
                marked: false,
                free: false,
                has_host_hooks: obj.has_host_hooks,
                is_proto: obj.is_proto,
                host: None,
            });
        }
        dst
    }
    #[inline]
    pub fn mega_ic_insert(&mut self, shape_ptr: usize, atom: u32, slot: u32, keep: Rc<Shape>) {
        if self.mega_ic.is_empty() {
            self.mega_ic = vec![MegaIcEntry::default(); MEGA_IC_SIZE];
        }
        let idx = mega_ic_index(shape_ptr, atom);
        self.mega_ic[idx] = MegaIcEntry { shape: shape_ptr, atom, slot, keep: Some(keep) };
    }
    #[inline]
    pub fn proto_mega_ic_insert(
        &mut self,
        receiver_shape: usize,
        receiver_proto: u32,
        atom: u32,
        holder: u32,
        slot: u32,
        keep: Option<Rc<Shape>>,
    ) {
        if self.proto_mega_ic.is_empty() {
            self.proto_mega_ic = vec![ProtoMegaIcEntry::default(); PROTO_MEGA_IC_SIZE];
        }
        let idx = proto_mega_ic_index(receiver_shape, receiver_proto, atom);
        self.proto_mega_ic[idx] = ProtoMegaIcEntry {
            receiver_shape,
            receiver_proto,
            atom,
            holder,
            slot,
            epoch: self.proto_epoch,
            keep,
        };
    }
    /// Marks `p` as a prototype object so any subsequent structural mutation on `p`
    /// invalidates `proto_epoch`.
    #[inline(always)]
    pub fn mark_proto(&mut self, p: ObjId) {
        let i = p.0 as usize;
        if i < self.objects.len() && !self.objects[i].is_proto {
            self.objects[i].is_proto = true;
        }
    }
    /// Bumps the prototype-chain invalidation epoch (never 0).
    #[inline(always)]
    pub fn bump_proto_epoch(&mut self) {
        self.proto_epoch = self.proto_epoch.wrapping_add(1);
        if self.proto_epoch == 0 {
            self.proto_epoch = 1;
        }
    }
    /// If `o` is used as a prototype, bumps `proto_epoch`.
    #[inline(always)]
    pub fn maybe_bump_proto_epoch(&mut self, o: ObjId) {
        if self.get(o).is_proto {
            self.bump_proto_epoch();
        }
    }
    /// Sets `o.proto = proto`, marks the new prototype as `is_proto`, and bumps `proto_epoch`.
    #[inline]
    pub fn set_proto(&mut self, o: ObjId, proto: Option<ObjId>) {
        if let Some(p) = proto {
            self.mark_proto(p);
        }
        self.get_mut(o).proto = proto;
        self.bump_proto_epoch();
    }
    /// Clones `src` environment (for `Op::CopyEnv`), reusing a recycled slot vector when available.
    #[inline]
    pub fn clone_env(&mut self, src: EnvId) -> EnvId {
        let si = (src.0 as usize).min(self.envs.len().saturating_sub(1));
        let parent = self.envs[si].parent;
        let is_inline = self.envs[si].inline_one;
        let nslots = if is_inline { 1 } else { self.envs[si].slots.len() };
        self.allocated += 1;
        self.bytes += 64 + nslots * 16;
        if is_inline {
            let v = self.envs[si].inline.clone();
            if let Some(i) = self.free_envs.pop() {
                let di = i as usize;
                if di != si {
                    let e = &mut self.envs[di];
                    e.parent = parent;
                    e.inline = v;
                    e.inline_one = true;
                    e.slots.clear();
                    e.with_obj = None;
                    e.eval_vars = None;
                    e.marked = false;
                    e.free = false;
                    return EnvId(i);
                }
                self.free_envs.push(i);
            }
            self.envs.push(Env { parent, inline: v, slots: Vec::new(), with_obj: None, eval_vars: None, inline_one: true, marked: false, free: false });
            return EnvId(self.envs.len() as u32 - 1);
        }
        if let Some(i) = self.free_envs.pop() {
            let di = i as usize;
            if di != si {
                self.envs[di].parent = parent;
                self.envs[di].inline = None;
                self.envs[di].inline_one = false;
                self.envs[di].with_obj = None;
                self.envs[di].eval_vars = None;
                self.envs[di].marked = false;
                self.envs[di].free = false;
                self.envs[di].slots.clear();
                self.envs[di].slots.reserve(nslots);
                for s in 0..nslots {
                    let v = self.envs[si].slots[s].clone();
                    self.envs[di].slots.push(v);
                }
                return EnvId(i);
            }
            self.free_envs.push(i);
        }
        let slots = self.envs[si].slots.clone();
        self.envs.push(Env { parent, inline: None, slots, with_obj: None, eval_vars: None, inline_one: false, marked: false, free: false });
        EnvId(self.envs.len() as u32 - 1)
    }
    /// Bump-allocates `n` uninitialized `Prop` slots from the active `PropSlab` (5 instructions, zero `malloc`).
    #[inline(always)]
    fn alloc_prop_slice(&mut self, n: usize) -> (*mut Prop, usize) {
        if let Some(sid) = self.active_prop_slab {
            if let Some(slab) = self.prop_slabs[sid].as_mut() {
                if slab.used + n <= PROP_SLAB_CAP {
                    let ptr = unsafe { slab.buf.as_mut_ptr().add(slab.used) as *mut Prop };
                    slab.used += n;
                    return (ptr, sid);
                }
            }
        }
        self.alloc_prop_slice_slow(n)
    }
    #[cold]
    fn alloc_prop_slice_slow(&mut self, n: usize) -> (*mut Prop, usize) {
        let mut slab = self
            .recycled_prop_slabs
            .pop()
            .or_else(take_prop_slab)
            .unwrap_or_else(PropSlab::new);
        let ptr = slab.buf.as_mut_ptr() as *mut Prop;
        slab.used = n;
        let sid = if let Some(id) = self.free_prop_slabs.pop() {
            self.prop_slabs[id] = Some(slab);
            id
        } else {
            let id = self.prop_slabs.len();
            self.prop_slabs.push(Some(slab));
            id
        };
        self.active_prop_slab = Some(sid);
        (ptr, sid)
    }
    #[inline]
    pub fn take_array_elems(&mut self) -> Vec<Option<Value>> {
        self.free_array_elems.pop().unwrap_or_default()
    }
    /// Allocates a plain shaped object populated with the top `n` values popped from `val_stack`,
    /// bump-allocating `PropVec` slots from `prop_slabs` with zero per-object heap `malloc`.
    #[inline]
    pub fn alloc_shaped_pop(&mut self, proto: ObjId, shape: Rc<Shape>, n: usize) -> ObjId {
        self.allocated += 1;
        self.bytes += 128 + n * 56;
        self.mark_proto(proto);
        let vals = if n > 0 && n <= SHAPED_MAX && self.val_stack.len() >= n {
            let (dp, sid) = self.alloc_prop_slice(n);
            let start = self.val_stack.len() - n;
            unsafe {
                let sp = self.val_stack.as_ptr().add(start);
                for k in 0..n {
                    dp.add(k).write(Prop::data(sp.add(k).read(), WEC));
                }
                self.val_stack.set_len(start);
                PropVec::from_slab(dp, n, n, sid)
            }
        } else {
            let mut pv = self.free_prop_vecs.pop().map(PropVec::from_vec).unwrap_or_default();
            if self.val_stack.len() >= n {
                let start = self.val_stack.len() - n;
                pv.reserve_exact(n);
                unsafe {
                    let sp = self.val_stack.as_ptr().add(start);
                    let dp = pv.as_mut_ptr();
                    for k in 0..n {
                        dp.add(k).write(Prop::data(sp.add(k).read(), WEC));
                    }
                    pv.set_len(n);
                    self.val_stack.set_len(start);
                }
            }
            pv
        };
        if let Some(i) = self.free_objects.pop() {
            let slot = &mut self.objects[i as usize];
            slot.proto = Some(proto);
            slot.kind = Kind::Ordinary;
            slot.extensible = true;
            slot.marked = false;
            slot.free = false;
            slot.has_host_hooks = false;
            slot.is_proto = false;
            slot.host = None;
            slot.props = PropMap { shape: Some(shape), vals, dict: None };
            return ObjId(i);
        }
        self.objects.push(Object {
            proto: Some(proto),
            props: PropMap { shape: Some(shape), vals, dict: None },
            kind: Kind::Ordinary,
            extensible: true,
            marked: false,
            free: false,
            has_host_hooks: false,
            is_proto: false,
            host: None,
        });
        ObjId(self.objects.len() as u32 - 1)
    }
    /// Allocates a plain shaped object taking ownership of `n` contiguous `Value`s at `ptr`
    /// (for zero-sync JIT `Op::NewObjectShape`, bump-allocated from `prop_slabs`).
    #[inline]
    pub unsafe fn alloc_shaped_from_ptr(&mut self, proto: ObjId, shape: Rc<Shape>, ptr: *const Value, n: usize) -> ObjId {
        self.allocated += 1;
        self.bytes += 128 + n * 56;
        self.mark_proto(proto);
        let vals = if n > 0 && n <= SHAPED_MAX {
            let (dp, sid) = self.alloc_prop_slice(n);
            unsafe {
                for k in 0..n {
                    dp.add(k).write(Prop::data(ptr.add(k).read(), WEC));
                }
                PropVec::from_slab(dp, n, n, sid)
            }
        } else {
            let mut pv = self.free_prop_vecs.pop().map(PropVec::from_vec).unwrap_or_default();
            if pv.capacity() < n {
                pv.reserve_exact(n);
            }
            unsafe {
                let dp = pv.as_mut_ptr();
                for k in 0..n {
                    dp.add(k).write(Prop::data(ptr.add(k).read(), WEC));
                }
                pv.set_len(n);
            }
            pv
        };
        if let Some(i) = self.free_objects.pop() {
            let slot = &mut self.objects[i as usize];
            slot.proto = Some(proto);
            slot.kind = Kind::Ordinary;
            slot.extensible = true;
            slot.marked = false;
            slot.free = false;
            slot.has_host_hooks = false;
            slot.is_proto = false;
            slot.host = None;
            slot.props = PropMap { shape: Some(shape), vals, dict: None };
            return ObjId(i);
        }
        self.objects.push(Object {
            proto: Some(proto),
            props: PropMap { shape: Some(shape), vals, dict: None },
            kind: Kind::Ordinary,
            extensible: true,
            marked: false,
            free: false,
            has_host_hooks: false,
            is_proto: false,
            host: None,
        });
        ObjId(self.objects.len() as u32 - 1)
    }
    /// Allocates a plain dense Array object directly (avoiding temporary `Object` stack copies).
    #[inline]
    pub fn alloc_array(&mut self, proto: ObjId, elems: Vec<Option<Value>>, len: u32) -> ObjId {
        self.allocated += 1;
        self.bytes += 128 + (len as usize) * 16;
        self.mark_proto(proto);
        if let Some(i) = self.free_objects.pop() {
            let slot = &mut self.objects[i as usize];
            slot.proto = Some(proto);
            slot.kind = Kind::Array(ArrayData { elems, len, len_writable: true, sparse: 0 });
            slot.extensible = true;
            slot.marked = false;
            slot.free = false;
            slot.has_host_hooks = false;
            slot.is_proto = false;
            slot.host = None;
            return ObjId(i);
        }
        self.objects.push(Object {
            proto: Some(proto),
            props: PropMap::default(),
            kind: Kind::Array(ArrayData { elems, len, len_writable: true, sparse: 0 }),
            extensible: true,
            marked: false,
            free: false,
            has_host_hooks: false,
            is_proto: false,
            host: None,
        });
        ObjId(self.objects.len() as u32 - 1)
    }
    /// Allocates a dense array with a 3-slot shaped `PropMap` (e.g. RegExp match array
    /// with `index`, `input`, `groups`), bump-allocating its 3 `Prop`s from `prop_slabs`.
    #[inline]
    pub fn alloc_array_shaped3(
        &mut self,
        proto: ObjId,
        elems: Vec<Option<Value>>,
        len: u32,
        shape: Rc<Shape>,
        p0: Prop,
        p1: Prop,
        p2: Prop,
    ) -> ObjId {
        self.allocated += 1;
        self.bytes += 192 + (len as usize) * 16;
        self.mark_proto(proto);
        let (dp, sid) = self.alloc_prop_slice(3);
        // SAFETY: `alloc_prop_slice(3)` returned 3 uninitialized slots in `prop_slabs[sid]`.
        let vals = unsafe {
            dp.write(p0);
            dp.add(1).write(p1);
            dp.add(2).write(p2);
            PropVec::from_slab(dp, 3, 3, sid)
        };
        let props = PropMap { shape: Some(shape), vals, dict: None };
        if let Some(i) = self.free_objects.pop() {
            let slot = &mut self.objects[i as usize];
            slot.proto = Some(proto);
            slot.props = props;
            slot.kind = Kind::Array(ArrayData { elems, len, len_writable: true, sparse: 0 });
            slot.extensible = true;
            slot.marked = false;
            slot.free = false;
            slot.has_host_hooks = false;
            slot.is_proto = false;
            slot.host = None;
            return ObjId(i);
        }
        self.objects.push(Object {
            proto: Some(proto),
            props,
            kind: Kind::Array(ArrayData { elems, len, len_writable: true, sparse: 0 }),
            extensible: true,
            marked: false,
            free: false,
            has_host_hooks: false,
            is_proto: false,
            host: None,
        });
        ObjId(self.objects.len() as u32 - 1)
    }
    /// Allocates a native function object with a 2-slot shaped `PropMap` (`length`, `name`)
    /// bump-allocated from `prop_slabs` (eliminating per-builtin `Vec<Prop>` malloc/free churn).
    #[inline]
    pub fn alloc_native_shaped2(&mut self, proto: ObjId, native: Native, shape: Rc<Shape>, p0: Prop, p1: Prop) -> ObjId {
        self.allocated += 1;
        self.bytes += 192;
        self.mark_proto(proto);
        let shape = if shape.all_writable_data && !(p0.is_writable_data() && p1.is_writable_data()) {
            shape.non_plain()
        } else {
            shape
        };
        let (dp, sid) = self.alloc_prop_slice(2);
        // SAFETY: `alloc_prop_slice(2)` returned 2 uninitialized slots in `prop_slabs[sid]`.
        let vals = unsafe {
            dp.write(p0);
            dp.add(1).write(p1);
            PropVec::from_slab(dp, 2, 2, sid)
        };
        if let Some(i) = self.free_objects.pop() {
            let slot = &mut self.objects[i as usize];
            slot.proto = Some(proto);
            slot.kind = Kind::Native(Box::new(native));
            slot.extensible = true;
            slot.marked = false;
            slot.free = false;
            slot.has_host_hooks = false;
            slot.is_proto = false;
            slot.host = None;
            slot.props = PropMap { shape: Some(shape), vals, dict: None };
            return ObjId(i);
        }
        self.objects.push(Object {
            proto: Some(proto),
            props: PropMap { shape: Some(shape), vals, dict: None },
            kind: Kind::Native(Box::new(native)),
            extensible: true,
            marked: false,
            free: false,
            has_host_hooks: false,
            is_proto: false,
            host: None,
        });
        ObjId(self.objects.len() as u32 - 1)
    }
    /// Allocates a plain shaped object populated from `src[base..]` (used by `JSON.parse`),
    /// bump-allocated from `prop_slabs` with zero per-object `malloc`.
    #[inline]
    pub fn alloc_shaped_from(&mut self, proto: ObjId, shape: Rc<Shape>, src: &mut Vec<Value>, base: usize) -> ObjId {
        let n = src.len() - base;
        self.allocated += 1;
        self.bytes += 128 + n * 56;
        self.mark_proto(proto);
        let vals = if n > 0 && n <= SHAPED_MAX {
            let (dp, sid) = self.alloc_prop_slice(n);
            unsafe {
                let sp = src.as_ptr().add(base);
                for k in 0..n {
                    dp.add(k).write(Prop::data(sp.add(k).read(), WEC));
                }
                src.set_len(base);
                PropVec::from_slab(dp, n, n, sid)
            }
        } else {
            let mut pv = self.free_prop_vecs.pop().map(PropVec::from_vec).unwrap_or_default();
            if pv.capacity() < n {
                pv.reserve_exact(n);
            }
            unsafe {
                let sp = src.as_ptr().add(base);
                let dp = pv.as_mut_ptr();
                for k in 0..n {
                    dp.add(k).write(Prop::data(sp.add(k).read(), WEC));
                }
                pv.set_len(n);
                src.set_len(base);
            }
            pv
        };
        if let Some(i) = self.free_objects.pop() {
            let slot = &mut self.objects[i as usize];
            slot.proto = Some(proto);
            slot.kind = Kind::Ordinary;
            slot.extensible = true;
            slot.marked = false;
            slot.free = false;
            slot.has_host_hooks = false;
            slot.is_proto = false;
            slot.host = None;
            slot.props = PropMap { shape: Some(shape), vals, dict: None };
            return ObjId(i);
        }
        self.objects.push(Object {
            proto: Some(proto),
            props: PropMap { shape: Some(shape), vals, dict: None },
            kind: Kind::Ordinary,
            extensible: true,
            marked: false,
            free: false,
            has_host_hooks: false,
            is_proto: false,
            host: None,
        });
        ObjId(self.objects.len() as u32 - 1)
    }
    pub fn alloc(&mut self, mut o: Object) -> ObjId {
        self.allocated += 1;
        self.bytes += 128;
        if let Some(p) = o.proto {
            self.mark_proto(p);
        }
        if let Some(i) = self.free_objects.pop() {
            let slot = &mut self.objects[i as usize];
            o.props.take_capacity_from(&mut slot.props);
            *slot = o;
            return ObjId(i);
        }
        self.objects.push(o);
        ObjId(self.objects.len() as u32 - 1)
    }
    pub fn alloc_env(&mut self, parent: Option<EnvId>, nslots: usize) -> EnvId {
        self.allocated += 1;
        self.bytes += 64 + nslots * 16;
        if nslots == 1 {
            if let Some(i) = self.free_envs.pop() {
                let e = &mut self.envs[i as usize];
                e.parent = parent;
                e.inline = None;
                e.inline_one = true;
                e.slots.clear();
                e.with_obj = None;
                e.eval_vars = None;
                e.marked = false;
                e.free = false;
                return EnvId(i);
            }
            self.envs.push(Env { parent, inline: None, slots: Vec::new(), with_obj: None, eval_vars: None, inline_one: true, marked: false, free: false });
            return EnvId(self.envs.len() as u32 - 1);
        }
        if let Some(i) = self.free_envs.pop() {
            // Reuse the dead environment's slot vector (the collector leaves it empty).
            let e = &mut self.envs[i as usize];
            e.parent = parent;
            e.inline = None;
            e.inline_one = false;
            e.slots.clear();
            e.slots.reserve(nslots);
            for _ in 0..nslots {
                e.slots.push(None);
            }
            e.with_obj = None;
            e.eval_vars = None;
            e.marked = false;
            e.free = false;
            return EnvId(i);
        }
        let e = Env { parent, inline: None, slots: vec![None; nslots], with_obj: None, eval_vars: None, inline_one: false, marked: false, free: false };
        self.envs.push(e);
        EnvId(self.envs.len() as u32 - 1)
    }
    /// Frees an environment that nothing can refer to any more (see
    /// `FuncProto::env_local`), as the collector would.
    pub fn free_env(&mut self, id: EnvId) {
        let i = id.0 as usize;
        if i == 0 || i >= self.envs.len() || self.envs[i].free {
            return;
        }
        let e = &mut self.envs[i];
        e.free = true;
        e.marked = false;
        let nslots = if e.inline_one { 1 } else { e.slots.len() };
        self.bytes = self.bytes.saturating_sub(64 + nslots * 16);
        e.inline = None;
        e.inline_one = false;
        if e.slots.capacity() > 32 {
            e.slots = Vec::new();
        } else {
            e.slots.clear();
        }
        e.parent = None;
        e.with_obj = None;
        e.eval_vars = None;
        self.free_envs.push(i as u32);
        self.allocated = self.allocated.saturating_sub(1);
    }
    #[inline]
    pub fn get(&self, id: ObjId) -> &Object {
        match self.objects.get(id.0 as usize) {
            Some(o) => o,
            None => &self.objects[0],
        }
    }
    #[inline]
    pub fn get_mut(&mut self, id: ObjId) -> &mut Object {
        let i = if (id.0 as usize) < self.objects.len() { id.0 as usize } else { 0 };
        &mut self.objects[i]
    }
    #[inline]
    pub fn env(&self, id: EnvId) -> &Env {
        &self.envs[(id.0 as usize).min(self.envs.len().saturating_sub(1))]
    }
    #[inline]
    pub fn env_mut(&mut self, id: EnvId) -> &mut Env {
        let i = (id.0 as usize).min(self.envs.len().saturating_sub(1));
        &mut self.envs[i]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::Atom;

    fn k(i: u32) -> PropKey {
        PropKey::Atom(Atom(1000 + i))
    }
    fn map(keys: &[u32]) -> PropMap {
        let mut m = PropMap::default();
        for &i in keys {
            m.insert(k(i), Prop::data(Value::Number(i as f64), WEC));
        }
        m
    }

    #[test]
    fn sizes() {
        // Keys live in the shared shape: a map is a shape pointer, the values
        // and an (unused unless in dictionary mode) box pointer.
        assert_eq!(std::mem::size_of::<PropMap>(), 40);
        assert_eq!(std::mem::size_of::<Prop>(), 32);
        assert!(std::mem::size_of::<crate::bytecode::PropIc>() <= 48, "PropIc grew to {} bytes", std::mem::size_of::<crate::bytecode::PropIc>());
    }

    #[test]
    fn same_construction_order_shares_a_shape() {
        let a = map(&[1, 2, 3]);
        let b = map(&[1, 2, 3]);
        let c = map(&[1, 3, 2]);
        assert_eq!(a.token(), b.token());
        assert_ne!(a.token(), c.token());
        assert_eq!(PropMap::default().token(), PropMap::default().token());
        // Intermediate shapes stay alive through their children, so a later
        // object built the same way still meets the same shape.
        drop(a);
        let d = map(&[1, 2, 3]);
        assert_eq!(b.token(), d.token());
        assert_eq!(d.slot_of(k(3)), Some(2));
        assert_eq!(d.keys(), vec![k(1), k(2), k(3)]);
    }

    #[test]
    fn overwrite_keeps_shape_delete_and_growth_go_to_dictionary() {
        let mut a = map(&[1, 2]);
        // (Inline caches hold the shapes they remember, so a freed shape's
        // address cannot come back as another token while it is cached.)
        let _keep = a.shape().cloned();
        let t = a.token();
        a.insert(k(1), Prop::data(Value::Null, W));
        assert_eq!(a.token(), t);
        assert!(a.get(k(1)).is_some_and(|p| p.flags == W));
        a.remove(k(1));
        assert_ne!(a.token(), t);
        assert_eq!(a.keys(), vec![k(2)]);
        let _keep2 = a.shape().cloned();
        let t2 = a.token();
        a.insert(k(5), Prop::data(Value::Null, W));
        assert_ne!(a.token(), t2, "adding a key to a dictionary changes its identity");
        let big = map(&(0..100).collect::<Vec<_>>());
        assert_eq!(big.len(), 100);
        assert_eq!(big.keys(), (0..100).map(k).collect::<Vec<_>>());
        assert!((0..100).all(|i| big.get(k(i)).is_some()));
        assert_eq!(big.iter().count(), 100);
    }

    fn n(i: u32) -> Value {
        Value::Number(i as f64)
    }
    fn key(e: Option<(Value, Value)>) -> Option<f64> {
        match e {
            Some((Value::Number(k), _)) => Some(k),
            _ => None,
        }
    }

    #[test]
    fn map_tombstones_are_compacted_and_cursors_follow() {
        // LRU-style churn: delete the oldest key, insert a new one. The
        // entry vector stays proportional to the live entries.
        let mut m = MapData::default();
        for i in 0..100 {
            m.set(n(i), n(i));
        }
        for i in 100..100_000 {
            assert!(m.delete(&n(i - 100)));
            m.set(n(i), n(i));
        }
        assert_eq!(m.live, 100);
        assert!(m.entries.len() <= 2 * 100 + 9, "entries grew to {}", m.entries.len());

        // A cursor in the middle of a compaction keeps its place: it has
        // returned 0..10; deleting 0..60 compacts; the next entry is 60.
        let mut m = MapData::default();
        for i in 0..100 {
            m.set(n(i), n(i));
        }
        let c = m.open_cursor();
        let behind = m.open_cursor();
        let ahead = m.open_cursor();
        for _ in 0..10 {
            m.next_entry(c);
        }
        while m.next_entry(ahead).is_some() {}
        for i in 0..60 {
            m.delete(&n(i));
        }
        assert!(m.entries.len() < 50, "compacted");
        assert_eq!(key(m.next_entry(c)), Some(60.0));
        assert_eq!(key(m.next_entry(behind)), Some(60.0));
        m.set(n(1000), n(0));
        assert_eq!(key(m.next_entry(ahead)), Some(1000.0), "a finished walk sees later inserts");
        for _ in 61..100 {
            m.next_entry(c);
        }
        assert_eq!(key(m.next_entry(c)), Some(1000.0));
        assert_eq!(key(m.next_entry(c)), None);

        // clear() frees the slots and restarts open cursors for new entries.
        m.clear();
        assert!(m.entries.is_empty());
        m.set(n(7), n(7));
        assert_eq!(key(m.next_entry(behind)), Some(7.0));
        for c in [c, behind, ahead] {
            m.close_cursor(c);
        }
        assert_eq!(m.open_cursors(), 0);
    }
}
