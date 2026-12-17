//! RegExp objects (ECMA-262 §22.2) on top of the engine in `crate::regex`.

use super::R;
use crate::bytecode::{FuncProto, Op, REG_FLAG};
use crate::heap::*;
use crate::interner::{atoms, sym};
use crate::interp::Runtime;
use crate::ops::arg;
use crate::regex::{Captures, Flags, MatchError, Regex};
use crate::value::{JsStr, ObjId, PropKey, Value};
use std::cell::{Cell, UnsafeCell};
use std::rc::{Rc, Weak};

#[derive(Copy, Clone)]
enum FastRegexPlan {
    /// Fall back to full `Regex` VM.
    None,
    /// Single exact ASCII literal char (e.g. `/-/`), `!ignore_case && !sticky && !unicode && !unicode_sets`.
    SingleChar(u16),
    /// Single ASCII character range `[lo-hi]` (e.g. `/[A-Z]/`), `!ignore_case && !sticky && !unicode && !unicode_sets`.
    CharRange(u16, u16),
    /// One or more ASCII characters in `[lo-hi]+` (e.g. `/\d+/`, `/[0-9]+/`),
    /// `!ignore_case && !sticky && !unicode && !unicode_sets`.
    CharRangePlus(u16, u16),
    /// Exact ASCII literal char followed by 1-group ASCII range `x([lo-hi])` (e.g. `/-([a-z])/`),
    /// `!ignore_case && !sticky && !unicode && !unicode_sets`.
    LitCapRange { lit: u16, lo: u16, hi: u16 },
    /// Start-anchored optional ASCII char + ASCII literal bytes, case-insensitive (e.g. `/^-?webkit/i`),
    /// `ignore_case && !multiline && !sticky && !unicode && !unicode_sets`.
    StartOptLitAsciiCI { opt: u8, lit: [u8; 16], len: u8 },
}

#[inline]
fn is_plain_regex_char(u: u16) -> bool {
    u < 128
        && !matches!(
            u as u8,
            b'^' | b'$' | b'\\' | b'.' | b'*' | b'+' | b'?' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'|' | b'/'
        )
}

#[inline]
fn is_plain_class_endpoint(u: u16) -> bool {
    u < 128 && !matches!(u as u8, b'^' | b'\\' | b']' | b'-')
}

fn analyze_fast_regex_plan(pat: &[u16], f: Flags) -> FastRegexPlan {
    if f.sticky || f.unicode || f.unicode_sets {
        return FastRegexPlan::None;
    }
    if !f.ignore_case {
        if pat.len() == 1 && is_plain_regex_char(pat[0]) {
            return FastRegexPlan::SingleChar(pat[0]);
        }
        if pat.len() == 5
            && pat[0] == b'[' as u16
            && pat[2] == b'-' as u16
            && pat[4] == b']' as u16
            && is_plain_class_endpoint(pat[1])
            && is_plain_class_endpoint(pat[3])
            && pat[1] <= pat[3]
        {
            return FastRegexPlan::CharRange(pat[1], pat[3]);
        }
        if pat.len() == 3 && pat[0] == b'\\' as u16 && pat[1] == b'd' as u16 && pat[2] == b'+' as u16 {
            return FastRegexPlan::CharRangePlus(b'0' as u16, b'9' as u16);
        }
        if pat.len() == 6
            && pat[0] == b'[' as u16
            && pat[2] == b'-' as u16
            && pat[4] == b']' as u16
            && pat[5] == b'+' as u16
            && is_plain_class_endpoint(pat[1])
            && is_plain_class_endpoint(pat[3])
            && pat[1] <= pat[3]
        {
            return FastRegexPlan::CharRangePlus(pat[1], pat[3]);
        }
        if pat.len() == 8
            && is_plain_regex_char(pat[0])
            && pat[1] == b'(' as u16
            && pat[2] == b'[' as u16
            && pat[4] == b'-' as u16
            && pat[6] == b']' as u16
            && pat[7] == b')' as u16
            && is_plain_class_endpoint(pat[3])
            && is_plain_class_endpoint(pat[5])
            && pat[3] <= pat[5]
        {
            return FastRegexPlan::LitCapRange { lit: pat[0], lo: pat[3], hi: pat[5] };
        }
        return FastRegexPlan::None;
    }
    if !f.multiline
        && pat.len() >= 4
        && pat.len() <= 19
        && pat[0] == b'^' as u16
        && is_plain_regex_char(pat[1])
        && pat[2] == b'?' as u16
    {
        let mut lit = [0u8; 16];
        let len = pat.len() - 3;
        for (i, &u) in pat[3..].iter().enumerate() {
            if !is_plain_regex_char(u) {
                return FastRegexPlan::None;
            }
            lit[i] = (u as u8).to_ascii_lowercase();
        }
        return FastRegexPlan::StartOptLitAsciiCI {
            opt: (pat[1] as u8).to_ascii_lowercase(),
            lit,
            len: len as u8,
        };
    }
    FastRegexPlan::None
}

struct RegexSiteEntry {
    code_ptr: usize,
    idx: u32,
    proto: Weak<FuncProto>,
    re: Rc<Regex>,
    f: Flags,
    plan: FastRegexPlan,
    ngroups: usize,
    has_group_names: bool,
}

struct PureCaseCbEntry {
    proto_ptr: usize,
    proto: Weak<FuncProto>,
    cb: Option<PureCaseCb>,
}

const REGEX_SITE_CACHE_LEN: usize = 64;
const REGEX_SITE_CACHE_MASK: usize = REGEX_SITE_CACHE_LEN - 1;
const PURE_CASE_CB_CACHE_LEN: usize = 32;
const PURE_CASE_CB_CACHE_MASK: usize = PURE_CASE_CB_CACHE_LEN - 1;

thread_local! {
    /// Prebuilt `[lastIndex]` shape for newly allocated `RegExp` objects.
    static REGEXP_SHAPE: Rc<Shape> = Shape::of(&[PropKey::Atom(atoms::LAST_INDEX)]);

    /// Direct-mapped per-site cache of compiled `(Rc<Regex>, Flags, FastRegexPlan)` for `Op::RegExp(idx)`.
    static REGEX_SITE_CACHE: UnsafeCell<Box<[Option<RegexSiteEntry>; REGEX_SITE_CACHE_LEN]>> =
        UnsafeCell::new(Box::new([const { None }; REGEX_SITE_CACHE_LEN]));

    /// Direct-mapped cache of `analyze_pure_case_replace_cb(fn_proto)` results.
    static PURE_CASE_CB_CACHE: UnsafeCell<[Option<PureCaseCbEntry>; PURE_CASE_CB_CACHE_LEN]> =
        UnsafeCell::new([const { None }; PURE_CASE_CB_CACHE_LEN]);

    /// Canonical `RegExp.prototype.flags` strings for all 256 8-bit flag combinations.
    static FLAGS_STRS: [JsStr; 256] = std::array::from_fn(|bits| {
        let mut s = String::with_capacity(8);
        if bits & 1 != 0 { s.push('d'); }
        if bits & 2 != 0 { s.push('g'); }
        if bits & 4 != 0 { s.push('i'); }
        if bits & 8 != 0 { s.push('m'); }
        if bits & 16 != 0 { s.push('s'); }
        if bits & 32 != 0 { s.push('u'); }
        if bits & 64 != 0 { s.push('v'); }
        if bits & 128 != 0 { s.push('y'); }
        JsStr::new(&s)
    });

    /// Cached `(rt_addr, regexp_proto_id, proto_epoch, proto_token)` confirming that
    /// `RegExp.prototype`'s 9 flag getters are untouched.
    static REGEXP_PROTO_FLAGS_OK: Cell<(usize, u32, u64, usize)> = const { Cell::new((0, 0, u64::MAX, 0)) };
}

#[derive(Copy, Clone)]
enum PureCaseCb {
    /// `function (c) { return prefix + c.toLowerCase(); }` (or `toUpperCase()`)
    PrefixCase { prefix_ci: u32, upper: bool },
    /// `function (c) { return c.toLowerCase(); }` (or `toUpperCase()`)
    CaseOnly { upper: bool },
}

#[inline]
fn analyze_pure_case_replace_cb(proto: &FuncProto) -> Option<PureCaseCb> {
    if !proto.no_env
        || proto.needs_args
        || proto.is_generator
        || proto.is_async
        || proto.is_class_ctor()
        || proto.eval_code
    {
        return None;
    }
    let &p0 = proto.param_slots.first()?;
    if p0 & REG_FLAG == 0 {
        return None;
    }
    let c_reg = p0 & !REG_FLAG;
    let ops = proto.ops.get(proto.entry_pc..)?;
    let case_of_ic = |ic: u32| -> Option<bool> {
        let name = proto.ics.get(ic as usize)?.name;
        if name == atoms::TO_LOWER_CASE {
            Some(false)
        } else if name == atoms::TO_UPPER_CASE {
            Some(true)
        } else {
            None
        }
    };
    let is_c_reg = |op: Op| match op {
        Op::GetReg(r) | Op::GetRegChecked { slot: r, .. } => r == c_reg,
        _ => false,
    };
    if ops.len() >= 6 {
        if let (Op::Const(prefix_ci), op1, Op::GetMethod(ic), Op::Call(0), Op::Add, Op::Return) =
            (ops[0], ops[1], ops[2], ops[3], ops[4], ops[5])
        {
            if is_c_reg(op1) && matches!(proto.consts.get(prefix_ci as usize), Some(Value::String(_))) {
                if let Some(upper) = case_of_ic(ic) {
                    return Some(PureCaseCb::PrefixCase { prefix_ci, upper });
                }
            }
        }
    }
    if ops.len() >= 4 {
        if let (op0, Op::GetMethod(ic), Op::Call(0), Op::Return) = (ops[0], ops[1], ops[2], ops[3]) {
            if is_c_reg(op0) {
                if let Some(upper) = case_of_ic(ic) {
                    return Some(PureCaseCb::CaseOnly { upper });
                }
            }
        }
    }
    None
}

#[inline]
fn cached_pure_case_replace_cb(proto: &Rc<FuncProto>) -> Option<PureCaseCb> {
    let proto_ptr = Rc::as_ptr(proto) as usize;
    let slot = (proto_ptr >> 4) & PURE_CASE_CB_CACHE_MASK;
    let hit = PURE_CASE_CB_CACHE.with(|cache| {
        // SAFETY: thread-local leaf lookup; no re-entrancy possible.
        let table = unsafe { &*cache.get() };
        if let Some(entry) = &table[slot] {
            if entry.proto_ptr == proto_ptr && entry.proto.strong_count() > 0 {
                return Some(entry.cb);
            }
        }
        None
    });
    if let Some(cb) = hit {
        return cb;
    }
    let cb = analyze_pure_case_replace_cb(proto);
    let old = PURE_CASE_CB_CACHE.with(|cache| {
        // SAFETY: thread-local leaf update; previous entry is dropped outside this borrow.
        let table = unsafe { &mut *cache.get() };
        table[slot].replace(PureCaseCbEntry {
            proto_ptr,
            proto: Rc::downgrade(proto),
            cb,
        })
    });
    drop(old);
    cb
}

#[inline(always)]
fn flags_bits(f: &Flags) -> usize {
    (f.has_indices as usize)
        | ((f.global as usize) << 1)
        | ((f.ignore_case as usize) << 2)
        | ((f.multiline as usize) << 3)
        | ((f.dot_all as usize) << 4)
        | ((f.unicode as usize) << 5)
        | ((f.unicode_sets as usize) << 6)
        | ((f.sticky as usize) << 7)
}

#[inline(always)]
fn slice_to_js_str(rt: &Runtime, sl: &[u16]) -> JsStr {
    if sl.len() == 1 && (sl[0] as usize) < rt.char_strs.len() {
        rt.char_strs[sl[0] as usize].clone()
    } else if sl.is_empty() {
        rt.interner.get(atoms::EMPTY).clone()
    } else {
        JsStr::from_slice(sl)
    }
}

/// What RegExpExec found.
enum Exec {
    Fail,
    /// A match by the built-in exec on this RegExp, as positions.
    Builtin(ObjId, Rc<Regex>, Captures),
    /// What a user-defined `exec` returned (not null).
    Object(Value),
}

pub(crate) fn init(rt: &mut Runtime) {
    let op = rt.intr.object_proto;
    let proto = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.intr.regexp_proto = proto;
    let ctor = rt.make_ctor("RegExp", 2, regexp_ctor, proto);
    rt.intr.regexp_ctor = ctor;
    rt.def_global("RegExp", Value::Object(ctor));
    rt.def_getter_sym(ctor, sym::SPECIES, "[Symbol.species]", super::promise::species);
    rt.def_fn(ctor, "escape", 1, regexp_escape);
    // The legacy static properties (Annex B proposal): what the last match found.
    for (name, f) in [("$1", legacy_1 as NativeFnPtr), ("$2", legacy_2), ("$3", legacy_3), ("$4", legacy_4), ("$5", legacy_5), ("$6", legacy_6), ("$7", legacy_7), ("$8", legacy_8), ("$9", legacy_9)] {
        rt.def_getter(ctor, name, f);
    }
    for (names, f) in [(["lastMatch", "$&"], legacy_0 as NativeFnPtr), (["lastParen", "$+"], legacy_last_paren), (["leftContext", "$`"], legacy_left), (["rightContext", "$'"], legacy_right), (["input", "$_"], legacy_input)] {
        for name in names {
            rt.def_getter(ctor, name, f);
        }
    }
    rt.intr.regexp_exec = rt.def_fn(proto, "exec", 1, exec);
    rt.intr.regexp_test = rt.def_fn(proto, "test", 1, test);
    rt.def_fn(proto, "toString", 0, to_string);
    rt.def_fn(proto, "compile", 2, compile);
    rt.def_getter(proto, "source", source);
    rt.def_getter(proto, "flags", flags);
    rt.def_getter(proto, "global", flag_global);
    rt.def_getter(proto, "ignoreCase", flag_ignore_case);
    rt.def_getter(proto, "multiline", flag_multiline);
    rt.def_getter(proto, "dotAll", flag_dot_all);
    rt.def_getter(proto, "unicode", flag_unicode);
    rt.def_getter(proto, "unicodeSets", flag_unicode_sets);
    rt.def_getter(proto, "sticky", flag_sticky);
    rt.def_getter(proto, "hasIndices", flag_has_indices);
    for (i, k) in FLAG_GETTERS.iter().enumerate() {
        if let Some(Prop { slot: Slot::Accessor { get: Some(g), .. }, .. }) = rt.heap.get(proto).props.get(PropKey::Atom(*k)) {
            rt.intr.regexp_flag_getters[i] = *g;
        }
    }
    rt.intr.regexp_sym_match = rt.def_fn_sym(proto, sym::MATCH, "[Symbol.match]", 1, sym_match);
    rt.def_fn_sym(proto, sym::MATCH_ALL, "[Symbol.matchAll]", 1, sym_match_all);
    rt.intr.regexp_sym_replace = rt.def_fn_sym(proto, sym::REPLACE, "[Symbol.replace]", 2, sym_replace);
    rt.def_fn_sym(proto, sym::SEARCH, "[Symbol.search]", 1, sym_search);
    rt.def_fn_sym(proto, sym::SPLIT, "[Symbol.split]", 2, sym_split);
    rt.heap.get_mut(proto).is_proto = true;
}

pub(crate) fn advance_index(s: &JsStr, i: usize, unicode: bool) -> usize {
    if !unicode {
        return i + 1;
    }
    let u = s.as_slice();
    if i + 1 < u.len() && (0xD800..0xDC00).contains(&u[i]) && (0xDC00..0xE000).contains(&u[i + 1]) {
        return i + 2;
    }
    i + 1
}

impl Runtime {
    fn compile_regex(&mut self, pattern: &JsStr, flags: &JsStr) -> Result<(Rc<Regex>, Flags), Value> {
        let f = match Flags::parse(flags.as_slice()) {
            Some(f) => f,
            None => return Err(self.syntax_error(&format!("Invalid flags supplied to RegExp constructor '{}'", flags))),
        };
        let key = (pattern.clone(), flags.clone());
        if let Some(re) = self.regex_cache.get(&key) {
            return Ok((re.clone(), f));
        }
        match Regex::new(pattern.as_slice(), f) {
            Ok(re) => {
                let re = Rc::new(re);
                if self.regex_cache.len() > 2000 {
                    self.regex_cache.clear();
                }
                self.regex_cache.insert(key, re.clone());
                Ok((re, f))
            }
            Err(msg) => Err(self.syntax_error(&format!("Invalid regular expression: /{}/: {}", pattern, msg))),
        }
    }

    /// Allocates a `RegExp` object with the prebuilt `[lastIndex]` shape and `lastIndex = 0`.
    #[inline]
    fn alloc_regexp_shaped(&mut self, pattern: JsStr, flags: JsStr, re: Rc<Regex>, f: Flags, proto: ObjId) -> ObjId {
        let shape = REGEXP_SHAPE.with(Rc::clone);
        let mut obj = Object::new(Some(proto), Kind::RegExp(Box::new(RegExpData { source: pattern, flags, re, f })));
        obj.props = PropMap::with_shape(shape, vec![Prop::data(Value::Number(0.0), W)]);
        self.alloc(obj)
    }

    /// RegExpCreate / RegExpInitialize.
    pub(crate) fn regexp_create(&mut self, pattern: &JsStr, flags: &JsStr, proto: ObjId) -> Result<ObjId, Value> {
        let (re, f) = self.compile_regex(pattern, flags)?;
        Ok(self.alloc_regexp_shaped(pattern.clone(), flags.clone(), re, f, proto))
    }

    /// Returns `true` when `RegExp.prototype` (`exec`, `test`, `[Symbol.match]`,
    /// `[Symbol.replace]`, and all 9 flag getters) and `String.prototype` (`match`, `replace`)
    /// are untouched, cached per `(Runtime, proto_epoch)`.
    #[inline]
    pub(crate) fn regexp_lit_protos_intact(&self) -> bool {
        let epoch = self.heap.proto_epoch;
        if self.regexp_lit_ok_epoch.get() == epoch {
            return true;
        }
        let rp = self.intr.regexp_proto;
        let sp = self.intr.string_proto;
        let rp_obj = self.heap.get(rp);
        let sp_obj = self.heap.get(sp);
        if !rp_obj.is_proto || !sp_obj.is_proto || rp_obj.has_host_hooks || sp_obj.has_host_hooks {
            return false;
        }
        let rp_props = &rp_obj.props;
        let sp_props = &sp_obj.props;
        let data_eq = |props: &PropMap, k: PropKey, id: ObjId| {
            matches!(props.get(k), Some(Prop { slot: Slot::Data(Value::Object(o)), .. }) if *o == id)
        };
        if !data_eq(rp_props, PropKey::Atom(atoms::EXEC), self.intr.regexp_exec)
            || !data_eq(rp_props, PropKey::Atom(atoms::TEST), self.intr.regexp_test)
            || !data_eq(rp_props, PropKey::Sym(sym::MATCH), self.intr.regexp_sym_match)
            || !data_eq(rp_props, PropKey::Sym(sym::REPLACE), self.intr.regexp_sym_replace)
            || !data_eq(sp_props, PropKey::Atom(atoms::MATCH), self.intr.string_match)
            || !data_eq(sp_props, PropKey::Atom(atoms::REPLACE), self.intr.string_replace)
        {
            return false;
        }
        for (k, &getter) in FLAG_GETTERS.iter().zip(&self.intr.regexp_flag_getters) {
            match rp_props.get(PropKey::Atom(*k)) {
                Some(Prop { slot: Slot::Accessor { get: Some(g), .. }, .. }) if *g == getter => {}
                _ => return false,
            }
        }
        self.regexp_lit_ok_epoch.set(epoch);
        true
    }

    /// Returns `true` when `String.prototype.toLowerCase` and `toUpperCase` are untouched built-ins.
    #[inline]
    pub(crate) fn string_case_protos_intact(&self) -> bool {
        let epoch = self.heap.proto_epoch;
        if self.string_case_ok_epoch.get() == epoch {
            return true;
        }
        let sp = self.intr.string_proto;
        let sp_obj = self.heap.get(sp);
        if !sp_obj.is_proto || sp_obj.has_host_hooks {
            return false;
        }
        let is_native = |k: PropKey, target: NativeFnPtr| -> bool {
            let Some(Prop { slot: Slot::Data(Value::Object(fn_id)), .. }) = sp_obj.props.get(k) else {
                return false;
            };
            matches!(
                &self.heap.get(*fn_id).kind,
                Kind::Native(n) if matches!(n.f, NativeFn::Ptr(p) if p as *const () as usize == target as *const () as usize)
            )
        };
        if !is_native(PropKey::Atom(atoms::TO_LOWER_CASE), super::string::to_lower_case)
            || !is_native(PropKey::Atom(atoms::TO_UPPER_CASE), super::string::to_upper_case)
        {
            return false;
        }
        self.string_case_ok_epoch.set(epoch);
        true
    }

    /// Returns `(Flags, FastRegexPlan, ngroups, has_group_names)` for `Op::RegExp(idx)` in the
    /// current top frame without cloning `Rc<FuncProto>` or `Rc<Regex>` on cache hit.
    #[inline]
    fn regexp_literal_plan_cached_cur(&mut self, idx: u32) -> Option<Result<(Flags, FastRegexPlan, usize, bool), Value>> {
        let code_ptr = Rc::as_ptr(&self.frames.last()?.code) as usize;
        let slot = ((code_ptr >> 4) ^ (idx as usize)) & REGEX_SITE_CACHE_MASK;
        let cached = REGEX_SITE_CACHE.with(|cache| {
            // SAFETY: thread-local leaf lookup; no re-entrancy possible.
            let table = unsafe { &*cache.get() };
            if let Some(entry) = &table[slot] {
                if entry.code_ptr == code_ptr && entry.idx == idx && entry.proto.strong_count() > 0 {
                    return Some((entry.f, entry.plan, entry.ngroups, entry.has_group_names));
                }
            }
            None
        });
        if let Some(quad) = cached {
            return Some(Ok(quad));
        }
        let code = self.frames.last()?.code.clone();
        Some(self.regexp_literal_plan_cached(&code, idx))
    }

    /// Returns `(Flags, FastRegexPlan, ngroups, has_group_names)` for `Op::RegExp(idx)` without
    /// cloning `Rc<Regex>` on cache hit.
    #[inline]
    fn regexp_literal_plan_cached(
        &mut self,
        code: &Rc<FuncProto>,
        idx: u32,
    ) -> Result<(Flags, FastRegexPlan, usize, bool), Value> {
        let code_ptr = Rc::as_ptr(code) as usize;
        let slot = ((code_ptr >> 4) ^ (idx as usize)) & REGEX_SITE_CACHE_MASK;
        let cached = REGEX_SITE_CACHE.with(|cache| {
            // SAFETY: thread-local leaf lookup; no re-entrancy possible.
            let table = unsafe { &*cache.get() };
            if let Some(entry) = &table[slot] {
                if entry.code_ptr == code_ptr && entry.idx == idx && entry.proto.strong_count() > 0 {
                    return Some((entry.f, entry.plan, entry.ngroups, entry.has_group_names));
                }
            }
            None
        });
        if let Some(quad) = cached {
            return Ok(quad);
        }
        let (re, f, plan) = self.regexp_literal_cached_with_plan(code, idx)?;
        Ok((f, plan, re.ngroups(), !re.group_names().is_empty()))
    }

    /// Returns the cached compiled `(Rc<Regex>, Flags, FastRegexPlan)` for `Op::RegExp(idx)`
    /// without allocating a JS `RegExp` object.
    #[inline]
    fn regexp_literal_cached_with_plan(
        &mut self,
        code: &Rc<FuncProto>,
        idx: u32,
    ) -> Result<(Rc<Regex>, Flags, FastRegexPlan), Value> {
        let Some((pattern, flags)) = code.regexes.get(idx as usize) else {
            let (re, f) = self.compile_regex(&JsStr::empty(), &JsStr::empty())?;
            return Ok((re, f, FastRegexPlan::None));
        };
        let code_ptr = Rc::as_ptr(code) as usize;
        let slot = ((code_ptr >> 4) ^ (idx as usize)) & REGEX_SITE_CACHE_MASK;
        let cached = REGEX_SITE_CACHE.with(|cache| {
            // SAFETY: thread-local leaf lookup; no re-entrancy possible.
            let table = unsafe { &*cache.get() };
            if let Some(entry) = &table[slot] {
                if entry.code_ptr == code_ptr && entry.idx == idx && entry.proto.strong_count() > 0 {
                    return Some((entry.re.clone(), entry.f, entry.plan));
                }
            }
            None
        });
        if let Some(triple) = cached {
            return Ok(triple);
        }
        let (re, f) = self.compile_regex(pattern, flags)?;
        let plan = analyze_fast_regex_plan(pattern.as_slice(), f);
        let ngroups = re.ngroups();
        let has_group_names = !re.group_names().is_empty();
        let old = REGEX_SITE_CACHE.with(|cache| {
            // SAFETY: thread-local leaf update; previous entry is dropped outside this borrow.
            let table = unsafe { &mut *cache.get() };
            table[slot].replace(RegexSiteEntry {
                code_ptr,
                idx,
                proto: Rc::downgrade(code),
                re: re.clone(),
                f,
                plan,
                ngroups,
                has_group_names,
            })
        });
        drop(old);
        Ok((re, f, plan))
    }

    /// Returns the cached compiled `(Rc<Regex>, Flags)` for `Op::RegExp(idx)` without
    /// allocating a JS `RegExp` object.
    #[inline]
    pub(crate) fn regexp_literal_cached(&mut self, code: &Rc<FuncProto>, idx: u32) -> Result<(Rc<Regex>, Flags), Value> {
        let (re, f, _) = self.regexp_literal_cached_with_plan(code, idx)?;
        Ok((re, f))
    }

    /// Escape-free fast path for `/lit/.flags` in the current frame (zero `Rc<FuncProto>` clone on hit).
    #[inline]
    pub(crate) fn regexp_lit_flags_cur(&mut self, idx: u32) -> Option<JsStr> {
        if !self.regexp_lit_protos_intact() {
            return None;
        }
        let (f, _, _, _) = self.regexp_literal_plan_cached_cur(idx)?.ok()?;
        Some(flags_string(&f))
    }

    /// Escape-free, zero-allocation fast path for `/lit/.flags.length` in the current frame.
    #[inline]
    pub(crate) fn regexp_lit_flags_len_cur(&mut self, idx: u32) -> Option<usize> {
        if !self.regexp_lit_protos_intact() {
            return None;
        }
        let (f, _, _, _) = self.regexp_literal_plan_cached_cur(idx)?.ok()?;
        Some(flags_bits(&f).count_ones() as usize)
    }

    /// Escape-free fast path for `/lit/.flags`.
    #[allow(dead_code)]
    #[inline]
    pub(crate) fn regexp_lit_flags(&mut self, code: &Rc<FuncProto>, idx: u32) -> Option<JsStr> {
        if !self.regexp_lit_protos_intact() {
            return None;
        }
        let (f, _, _, _) = self.regexp_literal_plan_cached(code, idx).ok()?;
        Some(flags_string(&f))
    }

    /// Escape-free fast path for `/lit/.test(s)` in the current frame (zero `Rc<FuncProto>` clone on hit).
    #[inline]
    pub(crate) fn regexp_lit_test_cur(&mut self, idx: u32, s: &JsStr) -> Option<Result<bool, Value>> {
        if !self.regexp_lit_protos_intact() {
            return None;
        }
        let (_, plan, _, _) = self.regexp_literal_plan_cached_cur(idx)?.ok()?;
        if let FastRegexPlan::StartOptLitAsciiCI { opt, lit, len } = plan {
            return Some(Ok(self.run_test_start_opt_lit_ci(s, opt, &lit, len as usize)));
        }
        let code = self.frames.last()?.code.clone();
        self.regexp_lit_test(&code, idx, s)
    }

    #[inline(always)]
    fn run_test_start_opt_lit_ci(&mut self, s: &JsStr, opt: u8, lit: &[u8; 16], n: usize) -> bool {
        let su = s.as_slice();
        let matches_lit = |start: usize| -> bool {
            if start + n > su.len() {
                return false;
            }
            let mut i = 0;
            while i < n {
                // SAFETY: `start + i < start + n <= su.len()`.
                let u = unsafe { *su.get_unchecked(start + i) };
                if u >= 128 || (u as u8).to_ascii_lowercase() != lit[i] {
                    return false;
                }
                i += 1;
            }
            true
        };
        let opt_hit = !su.is_empty() && su[0] < 128 && (su[0] as u8).to_ascii_lowercase() == opt;
        if opt_hit && matches_lit(1) {
            record_last_match_1(self, s, (0, 1 + n));
            return true;
        }
        if matches_lit(0) {
            record_last_match_1(self, s, (0, n));
            return true;
        }
        false
    }

    /// Escape-free fast path for `/lit/.test(s)` when `s` is already a `JsStr`.
    #[inline]
    pub(crate) fn regexp_lit_test(&mut self, code: &Rc<FuncProto>, idx: u32, s: &JsStr) -> Option<Result<bool, Value>> {
        if !self.regexp_lit_protos_intact() {
            return None;
        }
        let (_, plan, _, _) = self.regexp_literal_plan_cached(code, idx).ok()?;
        if let FastRegexPlan::StartOptLitAsciiCI { opt, lit, len } = plan {
            return Some(Ok(self.run_test_start_opt_lit_ci(s, opt, &lit, len as usize)));
        }
        let (re, f, _) = self.regexp_literal_cached_with_plan(code, idx).ok()?;
        let n_caps = re.ngroups() + 1;
        if n_caps > 16 {
            return None;
        }
        let input = s.as_slice();
        let mut caps = [None; 16];
        let matched = if f.sticky {
            re.match_at_into(input, 0, &mut caps[..n_caps])
        } else {
            re.find_from_into(input, 0, &mut caps[..n_caps])
        };
        match matched {
            Err(MatchError::StepLimit) => {
                Some(Err(self.range_error("Regular expression too complex (backtracking limit exceeded)")))
            }
            Ok(false) => Some(Ok(false)),
            Ok(true) => {
                let (ms, me) = caps[0].unwrap_or((0, 0));
                caps[0] = Some((ms, me));
                record_last_match(self, s, &caps[..n_caps]);
                Some(Ok(true))
            }
        }
    }

    #[inline]
    fn run_match_fast_plan(&mut self, plan: FastRegexPlan, s: &JsStr) -> Option<Value> {
        match plan {
            FastRegexPlan::SingleChar(ch) => {
                let input = s.as_slice();
                let mut count = 0usize;
                let mut last_pos = 0usize;
                for (i, &u) in input.iter().enumerate() {
                    if u == ch {
                        count += 1;
                        last_pos = i;
                    }
                }
                if count == 0 {
                    return Some(Value::Null);
                }
                record_last_match_1(self, s, (last_pos, last_pos + 1));
                let mut elems = self.heap.take_array_elems();
                elems.reserve(count);
                if (ch as usize) < self.char_strs.len() {
                    let ch_ref = &self.char_strs[ch as usize];
                    for _ in 0..count {
                        elems.push(Some(Value::String(ch_ref.clone())));
                    }
                } else {
                    let ch_str = JsStr::ascii_char(ch as u8);
                    for _ in 1..count {
                        elems.push(Some(Value::String(ch_str.clone())));
                    }
                    elems.push(Some(Value::String(ch_str)));
                }
                let len = elems.len() as u32;
                let ap = self.intr.array_proto;
                let a = self.heap.alloc_array(ap, elems, len);
                Some(Value::Object(a))
            }
            FastRegexPlan::CharRange(lo, hi) => {
                let input = s.as_slice();
                let mut elems: Option<Vec<Option<Value>>> = None;
                let mut last_pos = 0usize;
                for (i, &u) in input.iter().enumerate() {
                    if u >= lo && u <= hi {
                        last_pos = i;
                        let ch_str = if (u as usize) < self.char_strs.len() {
                            self.char_strs[u as usize].clone()
                        } else {
                            JsStr::from_slice(&[u])
                        };
                        elems.get_or_insert_with(|| self.heap.take_array_elems()).push(Some(Value::String(ch_str)));
                    }
                }
                match elems {
                    None => Some(Value::Null),
                    Some(elems) => {
                        record_last_match_1(self, s, (last_pos, last_pos + 1));
                        let len = elems.len() as u32;
                        let ap = self.intr.array_proto;
                        let a = self.heap.alloc_array(ap, elems, len);
                        Some(Value::Object(a))
                    }
                }
            }
            _ => None,
        }
    }

    /// Escape-free fast path for `s.match(/lit/g)` in the current frame (zero `Rc<FuncProto>` clone on hit).
    #[inline]
    pub(crate) fn str_match_regexp_lit_cur(&mut self, idx: u32, s: &JsStr) -> Option<Result<Value, Value>> {
        if !self.regexp_lit_protos_intact() {
            return None;
        }
        let (f, plan, ngroups, _) = self.regexp_literal_plan_cached_cur(idx)?.ok()?;
        let n_caps = ngroups + 1;
        if !f.global || n_caps > 16 {
            return None;
        }
        if let Some(v) = self.run_match_fast_plan(plan, s) {
            return Some(Ok(v));
        }
        let code = self.frames.last()?.code.clone();
        self.str_match_regexp_lit(&code, idx, s)
    }

    /// Zero-allocation fast path for counting matches of `s.match(/<single-char>/g)` when only
    /// the match count (`m.length`) is observed and the match array never escapes.
    #[inline]
    pub(crate) fn str_match_regexp_lit_count_cur(&mut self, idx: u32, s: &JsStr) -> Option<u32> {
        if !self.regexp_lit_protos_intact() {
            return None;
        }
        let (f, plan, ngroups, _) = self.regexp_literal_plan_cached_cur(idx)?.ok()?;
        if !f.global || ngroups != 0 {
            return None;
        }
        match plan {
            FastRegexPlan::SingleChar(ch) => {
                let su = s.as_slice();
                let mut count = 0u32;
                let mut last_idx = usize::MAX;
                for (i, &u) in su.iter().enumerate() {
                    if u == ch {
                        count += 1;
                        last_idx = i;
                    }
                }
                if count > 0 {
                    record_last_match_1(self, s, (last_idx, last_idx + 1));
                }
                Some(count)
            }
            _ => None,
        }
    }

    /// Escape-free fast path for `s.match(/lit/g)` when `s` is already a `JsStr`.
    #[inline]
    pub(crate) fn str_match_regexp_lit(&mut self, code: &Rc<FuncProto>, idx: u32, s: &JsStr) -> Option<Result<Value, Value>> {
        if !self.regexp_lit_protos_intact() {
            return None;
        }
        let (f, plan, ngroups, _) = self.regexp_literal_plan_cached(code, idx).ok()?;
        let n_caps = ngroups + 1;
        if !f.global || n_caps > 16 {
            return None;
        }
        if let Some(v) = self.run_match_fast_plan(plan, s) {
            return Some(Ok(v));
        }
        let (re, _, _) = self.regexp_literal_cached_with_plan(code, idx).ok()?;
        let unicode = f.unicode || f.unicode_sets;
        let input = s.as_slice();
        let mut caps = [None; 16];
        let mut last_caps: Option<[Option<(usize, usize)>; 16]> = None;
        let mut elems: Option<Vec<Option<Value>>> = None;
        let mut pos = 0usize;
        loop {
            if pos > input.len() {
                break;
            }
            let matched = if f.sticky {
                re.match_at_into(input, pos, &mut caps[..n_caps])
            } else {
                re.find_from_into(input, pos, &mut caps[..n_caps])
            };
            match matched {
                Err(MatchError::StepLimit) => {
                    return Some(Err(self.range_error("Regular expression too complex (backtracking limit exceeded)")));
                }
                Ok(false) => break,
                Ok(true) => {}
            }
            let (ms, me) = caps[0].unwrap_or((pos, pos));
            caps[0] = Some((ms, me));
            last_caps = Some(caps);
            let ms_str = slice_to_js_str(self, &input[ms..me]);
            elems.get_or_insert_with(|| self.heap.take_array_elems()).push(Some(Value::String(ms_str)));
            pos = if ms == me { advance_index(s, me, unicode) } else { me };
        }
        if let Some(lc) = last_caps {
            record_last_match(self, s, &lc[..n_caps]);
        }
        match elems {
            None => Some(Ok(Value::Null)),
            Some(elems) => {
                let len = elems.len() as u32;
                let ap = self.intr.array_proto;
                let a = self.heap.alloc_array(ap, elems, len);
                Some(Ok(Value::Object(a)))
            }
        }
    }

    #[inline]
    fn run_replace_str_fast_plan(
        &mut self,
        plan: FastRegexPlan,
        global: bool,
        s: &JsStr,
        r: &[u16],
        has_dollar: bool,
        is_dollar1: bool,
    ) -> Option<JsStr> {
        let su = s.as_slice();
        match plan {
            FastRegexPlan::LitCapRange { lit, lo, hi } if is_dollar1 || !has_dollar => {
                let limit = su.len().saturating_sub(1);
                // Find first match before touching any output buffer.
                let mut i = 0usize;
                let mut first_hit = usize::MAX;
                while i < limit {
                    // SAFETY: `i < limit` guarantees `i + 1 < su.len()`.
                    if unsafe { *su.get_unchecked(i) } == lit {
                        let c = unsafe { *su.get_unchecked(i + 1) };
                        if c >= lo && c <= hi {
                            first_hit = i;
                            break;
                        }
                    }
                    i += 1;
                }
                if first_hit == usize::MAX {
                    return Some(s.clone());
                }
                if is_dollar1 && su.len() <= 128 {
                    let mut buf = [const { std::mem::MaybeUninit::<u16>::uninit() }; 128];
                    let dst_base = buf.as_mut_ptr() as *mut u16;
                    // SAFETY: each match replaces 2 units with 1 unit, so `out_len < su.len() <= 128`.
                    unsafe {
                        if first_hit > 0 {
                            std::ptr::copy_nonoverlapping(su.as_ptr(), dst_base, first_hit);
                        }
                        *dst_base.add(first_hit) = *su.get_unchecked(first_hit + 1);
                        let mut out_len = first_hit + 1;
                        let mut last_m = (first_hit, first_hit + 2);
                        let mut next_pos = first_hit + 2;
                        if global {
                            let mut p = next_pos;
                            while p < limit {
                                if *su.get_unchecked(p) == lit {
                                    let c = *su.get_unchecked(p + 1);
                                    if c >= lo && c <= hi {
                                        let run = p - next_pos;
                                        if run > 0 {
                                            std::ptr::copy_nonoverlapping(su.as_ptr().add(next_pos), dst_base.add(out_len), run);
                                            out_len += run;
                                        }
                                        *dst_base.add(out_len) = c;
                                        out_len += 1;
                                        last_m = (p, p + 2);
                                        p += 2;
                                        next_pos = p;
                                        continue;
                                    }
                                }
                                p += 1;
                            }
                        }
                        let tail = su.len() - next_pos;
                        if tail > 0 {
                            std::ptr::copy_nonoverlapping(su.as_ptr().add(next_pos), dst_base.add(out_len), tail);
                            out_len += tail;
                        }
                        record_last_match_2(self, s, last_m, (last_m.0 + 1, last_m.1));
                        let out_slice = std::slice::from_raw_parts(dst_base, out_len);
                        return Some(JsStr::from_slice(out_slice));
                    }
                }
                let mut out = OutUnits::new();
                let mut next_pos = 0usize;
                let mut last_m = (first_hit, first_hit + 2);
                let mut p = first_hit;
                while p < limit {
                    // SAFETY: `p < limit` guarantees `p + 1 < su.len()`.
                    if unsafe { *su.get_unchecked(p) } == lit {
                        let c = unsafe { *su.get_unchecked(p + 1) };
                        if c >= lo && c <= hi {
                            out.extend_from_slice(&su[next_pos..p]);
                            if is_dollar1 {
                                out.push_unit(c);
                            } else {
                                out.extend_from_slice(r);
                            }
                            last_m = (p, p + 2);
                            p += 2;
                            next_pos = p;
                            if !global {
                                break;
                            }
                            continue;
                        }
                    }
                    p += 1;
                }
                record_last_match_2(self, s, last_m, (last_m.0 + 1, last_m.1));
                if next_pos < su.len() {
                    out.extend_from_slice(&su[next_pos..]);
                }
                Some(out.into_js_str())
            }
            FastRegexPlan::SingleChar(ch) if !has_dollar => {
                let first_hit = su.iter().position(|&u| u == ch);
                let Some(first) = first_hit else {
                    return Some(s.clone());
                };
                let mut out = OutUnits::new();
                out.extend_from_slice(&su[..first]);
                out.extend_from_slice(r);
                let mut last_m = (first, first + 1);
                let mut next_pos = first + 1;
                if global {
                    for (p, &u) in su.iter().enumerate().skip(next_pos) {
                        if u == ch {
                            out.extend_from_slice(&su[next_pos..p]);
                            out.extend_from_slice(r);
                            last_m = (p, p + 1);
                            next_pos = p + 1;
                        }
                    }
                }
                record_last_match_1(self, s, last_m);
                if next_pos < su.len() {
                    out.extend_from_slice(&su[next_pos..]);
                }
                Some(out.into_js_str())
            }
            FastRegexPlan::CharRange(lo, hi) if !has_dollar => {
                let first_hit = su.iter().position(|&u| u >= lo && u <= hi);
                let Some(first) = first_hit else {
                    return Some(s.clone());
                };
                let mut out = OutUnits::new();
                out.extend_from_slice(&su[..first]);
                out.extend_from_slice(r);
                let mut last_m = (first, first + 1);
                let mut next_pos = first + 1;
                if global {
                    for (p, &u) in su.iter().enumerate().skip(next_pos) {
                        if u >= lo && u <= hi {
                            out.extend_from_slice(&su[next_pos..p]);
                            out.extend_from_slice(r);
                            last_m = (p, p + 1);
                            next_pos = p + 1;
                        }
                    }
                }
                record_last_match_1(self, s, last_m);
                if next_pos < su.len() {
                    out.extend_from_slice(&su[next_pos..]);
                }
                Some(out.into_js_str())
            }
            FastRegexPlan::CharRangePlus(lo, hi) if !has_dollar => {
                let slen = su.len();
                let mut p = 0usize;
                while p < slen {
                    // SAFETY: `p < slen`.
                    let u = unsafe { *su.get_unchecked(p) };
                    if u >= lo && u <= hi {
                        break;
                    }
                    p += 1;
                }
                if p == slen {
                    return Some(s.clone());
                }
                let mut out = OutUnits::new();
                let mut next_pos = 0usize;
                let mut last_m = (p, p);
                while p < slen {
                    let u = unsafe { *su.get_unchecked(p) };
                    if u >= lo && u <= hi {
                        let ms = p;
                        p += 1;
                        while p < slen {
                            let c = unsafe { *su.get_unchecked(p) };
                            if c >= lo && c <= hi {
                                p += 1;
                            } else {
                                break;
                            }
                        }
                        out.extend_from_slice(&su[next_pos..ms]);
                        out.extend_from_slice(r);
                        last_m = (ms, p);
                        next_pos = p;
                        if !global {
                            break;
                        }
                    } else {
                        p += 1;
                    }
                }
                record_last_match_1(self, s, last_m);
                if next_pos < slen {
                    out.extend_from_slice(&su[next_pos..]);
                }
                Some(out.into_js_str())
            }
            _ => None,
        }
    }

    /// Escape-free fast path for `s.replace(/lit/, rep_str)` in the current frame (zero `Rc<FuncProto>` clone on hit).
    #[inline]
    pub(crate) fn str_replace_regexp_lit_str_cur(
        &mut self,
        idx: u32,
        s: &JsStr,
        replace_str: &JsStr,
    ) -> Option<Result<JsStr, Value>> {
        if !self.regexp_lit_protos_intact() {
            return None;
        }
        let (f, plan, ngroups, has_group_names) = self.regexp_literal_plan_cached_cur(idx)?.ok()?;
        let n_caps = ngroups + 1;
        if has_group_names || n_caps > 16 {
            return None;
        }
        let r = replace_str.as_slice();
        let has_dollar = r.contains(&(b'$' as u16));
        let is_dollar1 = r == [b'$' as u16, b'1' as u16] && n_caps >= 2;
        if let Some(out) = self.run_replace_str_fast_plan(plan, f.global, s, r, has_dollar, is_dollar1) {
            return Some(Ok(out));
        }
        let code = self.frames.last()?.code.clone();
        self.str_replace_regexp_lit_str(&code, idx, s, replace_str)
    }

    /// Escape-free, zero-allocation fast path for `s.replace(/lit/, rep_str).length` in the current frame.
    /// Computes the exact replaced length and updates `RegExp.$1..` / `lastMatch` without allocating the output string.
    #[inline]
    pub(crate) fn str_replace_regexp_lit_str_len_cur(
        &mut self,
        idx: u32,
        s: &JsStr,
        replace_str: &JsStr,
    ) -> Option<Result<usize, Value>> {
        if !self.regexp_lit_protos_intact() {
            return None;
        }
        let (f, plan, ngroups, has_group_names) = self.regexp_literal_plan_cached_cur(idx)?.ok()?;
        let n_caps = ngroups + 1;
        if has_group_names || n_caps > 16 {
            return None;
        }
        let su = s.as_slice();
        let slen = su.len();
        let r = replace_str.as_slice();
        let has_dollar = r.contains(&(b'$' as u16));
        let is_dollar1 = r == [b'$' as u16, b'1' as u16] && n_caps >= 2;
        match plan {
            FastRegexPlan::LitCapRange { lit, lo, hi } if is_dollar1 || !has_dollar => {
                let limit = slen.saturating_sub(1);
                let mut p = 0usize;
                let mut count = 0usize;
                let mut last_m = (0usize, 0usize);
                while p < limit {
                    // SAFETY: `p < limit` guarantees `p + 1 < slen`.
                    if unsafe { *su.get_unchecked(p) } == lit {
                        let c = unsafe { *su.get_unchecked(p + 1) };
                        if c >= lo && c <= hi {
                            count += 1;
                            last_m = (p, p + 2);
                            p += 2;
                            if !f.global {
                                break;
                            }
                            continue;
                        }
                    }
                    p += 1;
                }
                if count == 0 {
                    return Some(Ok(slen));
                }
                let rep_len = if is_dollar1 { 1 } else { r.len() };
                let out_len = (slen - count * 2).checked_add(count.checked_mul(rep_len)?)?;
                if out_len > self.max_str_len {
                    return None;
                }
                record_last_match_2(self, s, last_m, (last_m.0 + 1, last_m.1));
                return Some(Ok(out_len));
            }
            FastRegexPlan::CharRangePlus(lo, hi) if !has_dollar => {
                let mut p = 0usize;
                let mut count = 0usize;
                let mut matched_units = 0usize;
                let mut last_m = (0usize, 0usize);
                while p < slen {
                    // SAFETY: `p < slen`.
                    let u = unsafe { *su.get_unchecked(p) };
                    if u >= lo && u <= hi {
                        let start = p;
                        p += 1;
                        while p < slen {
                            let u2 = unsafe { *su.get_unchecked(p) };
                            if u2 >= lo && u2 <= hi {
                                p += 1;
                            } else {
                                break;
                            }
                        }
                        count += 1;
                        matched_units += p - start;
                        last_m = (start, p);
                        if !f.global {
                            break;
                        }
                    } else {
                        p += 1;
                    }
                }
                if count == 0 {
                    return Some(Ok(slen));
                }
                let out_len = (slen - matched_units).checked_add(count.checked_mul(r.len())?)?;
                if out_len > self.max_str_len {
                    return None;
                }
                record_last_match_1(self, s, last_m);
                return Some(Ok(out_len));
            }
            FastRegexPlan::SingleChar(ch) if !has_dollar => {
                let mut count = 0usize;
                let mut last_m = (0usize, 0usize);
                for (i, &u) in su.iter().enumerate() {
                    if u == ch {
                        count += 1;
                        last_m = (i, i + 1);
                        if !f.global {
                            break;
                        }
                    }
                }
                if count == 0 {
                    return Some(Ok(slen));
                }
                let out_len = (slen - count).checked_add(count.checked_mul(r.len())?)?;
                if out_len > self.max_str_len {
                    return None;
                }
                record_last_match_1(self, s, last_m);
                return Some(Ok(out_len));
            }
            FastRegexPlan::CharRange(lo, hi) if !has_dollar => {
                let mut count = 0usize;
                let mut last_m = (0usize, 0usize);
                for (i, &u) in su.iter().enumerate() {
                    if u >= lo && u <= hi {
                        count += 1;
                        last_m = (i, i + 1);
                        if !f.global {
                            break;
                        }
                    }
                }
                if count == 0 {
                    return Some(Ok(slen));
                }
                let out_len = (slen - count).checked_add(count.checked_mul(r.len())?)?;
                if out_len > self.max_str_len {
                    return None;
                }
                record_last_match_1(self, s, last_m);
                return Some(Ok(out_len));
            }
            _ => {}
        }
        self.str_replace_regexp_lit_str_cur(idx, s, replace_str).map(|res| res.map(|out| out.len()))
    }

    /// Escape-free fast path for `s.replace(/lit/, rep_str)` when both `s` and `rep_str` are `JsStr`.
    #[inline]
    pub(crate) fn str_replace_regexp_lit_str(
        &mut self,
        code: &Rc<FuncProto>,
        idx: u32,
        s: &JsStr,
        replace_str: &JsStr,
    ) -> Option<Result<JsStr, Value>> {
        if !self.regexp_lit_protos_intact() {
            return None;
        }
        let (f, plan, ngroups, has_group_names) = self.regexp_literal_plan_cached(code, idx).ok()?;
        let n_caps = ngroups + 1;
        if has_group_names || n_caps > 16 {
            return None;
        }
        let global = f.global;
        let unicode = f.unicode || f.unicode_sets;
        let su = s.as_slice();
        let r = replace_str.as_slice();
        let has_dollar = r.contains(&(b'$' as u16));
        let is_dollar1 = r == [b'$' as u16, b'1' as u16] && n_caps >= 2;
        if let Some(out) = self.run_replace_str_fast_plan(plan, global, s, r, has_dollar, is_dollar1) {
            return Some(Ok(out));
        }
        let (re, _, _) = self.regexp_literal_cached_with_plan(code, idx).ok()?;
        let mut caps = [None; 16];
        let mut last_caps: Option<[Option<(usize, usize)>; 16]> = None;
        let mut out = OutUnits::new();
        let mut next_pos = 0usize;
        let mut pos = 0usize;
        loop {
            if pos > su.len() {
                break;
            }
            let matched = if f.sticky {
                re.match_at_into(su, pos, &mut caps[..n_caps])
            } else {
                re.find_from_into(su, pos, &mut caps[..n_caps])
            };
            match matched {
                Err(MatchError::StepLimit) => {
                    return Some(Err(self.range_error("Regular expression too complex (backtracking limit exceeded)")));
                }
                Ok(false) => break,
                Ok(true) => {}
            }
            let (ms, me) = caps[0].unwrap_or((pos, pos));
            caps[0] = Some((ms, me));
            last_caps = Some(caps);
            if ms >= next_pos {
                out.extend_from_slice(&su[next_pos..ms]);
                if !has_dollar {
                    out.extend_from_slice(r);
                } else if is_dollar1 {
                    if let Some((a, b)) = caps[1] {
                        out.extend_from_slice(&su[a..b]);
                    }
                } else {
                    append_substitution_caps(&mut out, su, ms, me, &caps[..n_caps], r);
                }
                next_pos = me;
            }
            if !global {
                break;
            }
            pos = if ms == me { advance_index(s, me, unicode) } else { me };
        }
        if let Some(lc) = last_caps {
            record_last_match(self, s, &lc[..n_caps]);
            if next_pos < su.len() {
                out.extend_from_slice(&su[next_pos..]);
            }
            Some(Ok(out.into_js_str()))
        } else {
            Some(Ok(s.clone()))
        }
    }

    #[inline]
    fn run_replace_fn_pure_inner(
        &mut self,
        f: Flags,
        plan: FastRegexPlan,
        prefix_slice: &[u16],
        upper: bool,
        s: &JsStr,
    ) -> Option<JsStr> {
        let (lo, hi) = match plan {
            FastRegexPlan::CharRange(lo, hi) if hi < 128 => (lo, hi),
            FastRegexPlan::SingleChar(ch) if ch < 128 => (ch, ch),
            _ => return None,
        };
        let su = s.as_slice();
        // Scan for first matching character before touching any output buffer.
        let mut first_hit = usize::MAX;
        for (i, &u) in su.iter().enumerate() {
            if u >= lo && u <= hi {
                first_hit = i;
                break;
            }
        }
        if first_hit == usize::MAX {
            return Some(s.clone());
        }
        let plen = prefix_slice.len();
        if su.len().saturating_mul(plen + 1) <= 128 {
            let mut buf = [const { std::mem::MaybeUninit::<u16>::uninit() }; 128];
            let dst_base = buf.as_mut_ptr() as *mut u16;
            // SAFETY: every input unit expands to at most `plen + 1` units, so `out_len <= su.len() * (plen + 1) <= 128`.
            unsafe {
                if first_hit > 0 {
                    std::ptr::copy_nonoverlapping(su.as_ptr(), dst_base, first_hit);
                }
                let mut out_len = first_hit;
                if plen == 1 {
                    *dst_base.add(out_len) = *prefix_slice.get_unchecked(0);
                    out_len += 1;
                } else if plen > 1 {
                    std::ptr::copy_nonoverlapping(prefix_slice.as_ptr(), dst_base.add(out_len), plen);
                    out_len += plen;
                }
                let u0 = *su.get_unchecked(first_hit);
                *dst_base.add(out_len) = if upper {
                    (u0 as u8).to_ascii_uppercase() as u16
                } else {
                    (u0 as u8).to_ascii_lowercase() as u16
                };
                out_len += 1;
                let mut last_m = (first_hit, first_hit + 1);
                let mut next_pos = first_hit + 1;
                if f.global {
                    let mut i = next_pos;
                    let slen = su.len();
                    while i < slen {
                        let u = *su.get_unchecked(i);
                        if u >= lo && u <= hi {
                            let run = i - next_pos;
                            if run > 0 {
                                std::ptr::copy_nonoverlapping(su.as_ptr().add(next_pos), dst_base.add(out_len), run);
                                out_len += run;
                            }
                            if plen == 1 {
                                *dst_base.add(out_len) = *prefix_slice.get_unchecked(0);
                                out_len += 1;
                            } else if plen > 1 {
                                std::ptr::copy_nonoverlapping(prefix_slice.as_ptr(), dst_base.add(out_len), plen);
                                out_len += plen;
                            }
                            *dst_base.add(out_len) = if upper {
                                (u as u8).to_ascii_uppercase() as u16
                            } else {
                                (u as u8).to_ascii_lowercase() as u16
                            };
                            out_len += 1;
                            last_m = (i, i + 1);
                            next_pos = i + 1;
                        }
                        i += 1;
                    }
                }
                let tail = su.len() - next_pos;
                if tail > 0 {
                    std::ptr::copy_nonoverlapping(su.as_ptr().add(next_pos), dst_base.add(out_len), tail);
                    out_len += tail;
                }
                record_last_match_1(self, s, last_m);
                let out_slice = std::slice::from_raw_parts(dst_base, out_len);
                return Some(JsStr::from_slice(out_slice));
            }
        }
        let mut out = OutUnits::new();
        let mut next_pos = 0usize;
        let mut last_m = (first_hit, first_hit + 1);
        for (i, &u) in su.iter().enumerate().skip(first_hit) {
            if u >= lo && u <= hi {
                out.extend_from_slice(&su[next_pos..i]);
                if !prefix_slice.is_empty() {
                    out.extend_from_slice(prefix_slice);
                }
                let mapped = if upper {
                    (u as u8).to_ascii_uppercase() as u16
                } else {
                    (u as u8).to_ascii_lowercase() as u16
                };
                out.push_unit(mapped);
                last_m = (i, i + 1);
                next_pos = i + 1;
                if !f.global {
                    break;
                }
            }
        }
        record_last_match_1(self, s, last_m);
        if next_pos < su.len() {
            out.extend_from_slice(&su[next_pos..]);
        }
        Some(out.into_js_str())
    }

    /// Zero-closure, zero-`Rc<FuncProto>`-clone fast path for `s.replace(/[A-Z]/g, c => prefix + c.toLowerCase())`
    /// in the current top frame. Safe to call without syncing the JIT frame.
    #[inline]
    pub(crate) fn str_replace_regexp_lit_fn_pure_cur(
        &mut self,
        idx: u32,
        s: &JsStr,
        fn_idx: u32,
    ) -> Option<JsStr> {
        if !self.regexp_lit_protos_intact() || !self.string_case_protos_intact() {
            return None;
        }
        let (f, plan, ngroups, has_group_names) = self.regexp_literal_plan_cached_cur(idx)?.ok()?;
        if has_group_names || ngroups != 0 {
            return None;
        }
        if !matches!(plan, FastRegexPlan::CharRange(_, hi) if hi < 128)
            && !matches!(plan, FastRegexPlan::SingleChar(ch) if ch < 128)
        {
            return None;
        }
        let mut p_stack = [0u16; 8];
        let mut p_stack_len = 0usize;
        let (cb, prefix_owned): (PureCaseCb, Option<JsStr>) = {
            let fn_proto = self.frames.last()?.code.funcs.get(fn_idx as usize)?;
            let cb = cached_pure_case_replace_cb(fn_proto)?;
            let p = match cb {
                PureCaseCb::PrefixCase { prefix_ci, .. } => match fn_proto.consts.get(prefix_ci as usize)? {
                    Value::String(p) => {
                        let sl = p.as_slice();
                        if sl.len() <= p_stack.len() {
                            p_stack[..sl.len()].copy_from_slice(sl);
                            p_stack_len = sl.len();
                            None
                        } else {
                            Some(p.clone())
                        }
                    }
                    _ => return None,
                },
                PureCaseCb::CaseOnly { .. } => None,
            };
            (cb, p)
        };
        let upper = match cb {
            PureCaseCb::PrefixCase { upper, .. } | PureCaseCb::CaseOnly { upper } => upper,
        };
        let prefix_slice = match &prefix_owned {
            Some(p) => p.as_slice(),
            None => &p_stack[..p_stack_len],
        };
        self.run_replace_fn_pure_inner(f, plan, prefix_slice, upper, s)
    }

    /// Zero-closure, zero-JS-call fast path for `s.replace(/[A-Z]/g, c => prefix + c.toLowerCase())`
    /// and similar pure ASCII case-transform callbacks. Safe to call without syncing the JIT frame.
    #[inline]
    pub(crate) fn str_replace_regexp_lit_fn_pure(
        &mut self,
        code: &Rc<FuncProto>,
        idx: u32,
        s: &JsStr,
        fn_idx: u32,
    ) -> Option<JsStr> {
        if !self.regexp_lit_protos_intact() || !self.string_case_protos_intact() {
            return None;
        }
        let fn_proto = code.funcs.get(fn_idx as usize)?;
        let cb = cached_pure_case_replace_cb(fn_proto)?;
        let (f, plan, ngroups, has_group_names) = self.regexp_literal_plan_cached(code, idx).ok()?;
        if has_group_names || ngroups != 0 {
            return None;
        }
        let (prefix_slice, upper) = match cb {
            PureCaseCb::PrefixCase { prefix_ci, upper } => {
                let Value::String(p) = fn_proto.consts.get(prefix_ci as usize)? else {
                    return None;
                };
                (p.as_slice(), upper)
            }
            PureCaseCb::CaseOnly { upper } => (&[][..], upper),
        };
        self.run_replace_fn_pure_inner(f, plan, prefix_slice, upper, s)
    }

    /// Escape-free fast path for `s.replace(/lit/, function(...) { ... })` with 0 capture groups.
    /// Avoids allocating the `RegExp` object altogether, and skips closure allocation when there
    /// are zero matches.
    #[inline]
    pub(crate) fn str_replace_regexp_lit_fn(
        &mut self,
        code: &Rc<FuncProto>,
        idx: u32,
        s: &JsStr,
        fn_idx: u32,
        env: EnvId,
    ) -> Option<Result<JsStr, Value>> {
        if let Some(out) = self.str_replace_regexp_lit_fn_pure(code, idx, s, fn_idx) {
            return Some(Ok(out));
        }
        if !self.regexp_lit_protos_intact() {
            return None;
        }
        let (re, f, plan) = self.regexp_literal_cached_with_plan(code, idx).ok()?;
        if !re.group_names().is_empty() || re.ngroups() != 0 {
            return None;
        }
        let fn_proto = code.funcs.get(fn_idx as usize)?.clone();
        let global = f.global;
        let unicode = f.unicode || f.unicode_sets;
        let su = s.as_slice();
        let mut spans_stack = [(0usize, 0usize); 16];
        let mut spans_len = 0usize;
        let mut spans_heap: Vec<(usize, usize)> = Vec::new();
        let mut last_span: Option<(usize, usize)> = None;
        match plan {
            FastRegexPlan::CharRange(lo, hi) => {
                for (i, &u) in su.iter().enumerate() {
                    if u >= lo && u <= hi {
                        last_span = Some((i, i + 1));
                        if spans_heap.is_empty() && spans_len < spans_stack.len() {
                            spans_stack[spans_len] = (i, i + 1);
                            spans_len += 1;
                        } else {
                            if spans_heap.is_empty() {
                                spans_heap.reserve(32);
                                spans_heap.extend_from_slice(&spans_stack[..spans_len]);
                            }
                            spans_heap.push((i, i + 1));
                        }
                        if !global {
                            break;
                        }
                    }
                }
            }
            FastRegexPlan::SingleChar(ch) => {
                for (i, &u) in su.iter().enumerate() {
                    if u == ch {
                        last_span = Some((i, i + 1));
                        if spans_heap.is_empty() && spans_len < spans_stack.len() {
                            spans_stack[spans_len] = (i, i + 1);
                            spans_len += 1;
                        } else {
                            if spans_heap.is_empty() {
                                spans_heap.reserve(32);
                                spans_heap.extend_from_slice(&spans_stack[..spans_len]);
                            }
                            spans_heap.push((i, i + 1));
                        }
                        if !global {
                            break;
                        }
                    }
                }
            }
            _ => {
                let mut caps = [None; 1];
                let mut pos = 0usize;
                loop {
                    if pos > su.len() {
                        break;
                    }
                    let matched = if f.sticky {
                        re.match_at_into(su, pos, &mut caps)
                    } else {
                        re.find_from_into(su, pos, &mut caps)
                    };
                    match matched {
                        Err(MatchError::StepLimit) => {
                            return Some(Err(self.range_error("Regular expression too complex (backtracking limit exceeded)")));
                        }
                        Ok(false) => break,
                        Ok(true) => {}
                    }
                    let (ms, me) = caps[0].unwrap_or((pos, pos));
                    last_span = Some((ms, me));
                    if spans_heap.is_empty() && spans_len < spans_stack.len() {
                        spans_stack[spans_len] = (ms, me);
                        spans_len += 1;
                    } else {
                        if spans_heap.is_empty() {
                            spans_heap.reserve(32);
                            spans_heap.extend_from_slice(&spans_stack[..spans_len]);
                        }
                        spans_heap.push((ms, me));
                    }
                    if !global {
                        break;
                    }
                    pos = if ms == me { advance_index(s, me, unicode) } else { me };
                }
            }
        }
        let Some(ls) = last_span else {
            return Some(Ok(s.clone()));
        };
        record_last_match(self, s, &[Some(ls)]);
        let spans: &[(usize, usize)] = if spans_heap.is_empty() {
            &spans_stack[..spans_len]
        } else {
            &spans_heap
        };
        let fn_obj = self.make_closure_unrooted(fn_proto, env);
        let replace_value = Value::Object(fn_obj);
        // Root the freshly allocated closure on `val_stack` across all `call_value` invocations.
        self.heap.val_stack.push(replace_value.clone());
        let res = (|| -> Result<JsStr, Value> {
            let mut out = OutUnits::new();
            let mut next_pos = 0usize;
            for &(a, b) in spans {
                let matched_str = slice_to_js_str(self, &su[a..b]);
                let call_args = [
                    Value::String(matched_str),
                    Value::Number(a as f64),
                    Value::String(s.clone()),
                ];
                let rep_v = self.call_value(&replace_value, &Value::Undefined, &call_args)?;
                let rep = self.to_js_string(&rep_v)?;
                if a >= next_pos {
                    out.extend_from_slice(&su[next_pos..a]);
                    out.extend_from_slice(rep.as_slice());
                    next_pos = b;
                }
            }
            if next_pos < su.len() {
                out.extend_from_slice(&su[next_pos..]);
            }
            Ok(out.into_js_str())
        })();
        self.heap.val_stack.pop();
        Some(res)
    }

    /// Fast path for `Op::RegExp(idx)`: caches the compiled `(Rc<Regex>, Flags)` per
    /// `(FuncProto, idx)` site and allocates the `RegExp` object with the prebuilt `[lastIndex]` shape.
    pub(crate) fn regexp_create_literal(&mut self, code: &Rc<FuncProto>, idx: u32) -> Result<ObjId, Value> {
        let Some((pattern, flags)) = code.regexes.get(idx as usize) else {
            let proto = self.intr.regexp_proto;
            return self.regexp_create(&JsStr::empty(), &JsStr::empty(), proto);
        };
        let (re, f) = self.regexp_literal_cached(code, idx)?;
        let proto = self.intr.regexp_proto;
        Ok(self.alloc_regexp_shaped(pattern.clone(), flags.clone(), re, f, proto))
    }

    fn regexp_data(&self, v: &Value) -> Option<(ObjId, Rc<Regex>, Flags)> {
        match v {
            Value::Object(o) => match &self.heap.get(*o).kind {
                Kind::RegExp(d) => Some((*o, d.re.clone(), d.f)),
                _ => None,
            },
            _ => None,
        }
    }

    /// RegExpBuiltinExec (§22.2.7.2).
    pub(crate) fn regexp_builtin_exec(&mut self, ro: ObjId, s: &JsStr) -> Result<Value, Value> {
        let fast = {
            let ro_obj = self.heap.get(ro);
            if !ro_obj.has_host_hooks {
                if let Kind::RegExp(d) = &ro_obj.kind {
                    let n_caps = d.re.ngroups() + 1;
                    if n_caps <= 16 {
                        if let Some((sh, vals)) = ro_obj.props.shaped_vals() {
                            if sh.len() == 1 && sh.keys()[0] == PropKey::Atom(atoms::LAST_INDEX) {
                                match vals.first() {
                                    Some(Prop { slot: Slot::Data(Value::Number(n)), flags })
                                        if (*flags & W) != 0 && *n >= 0.0 && *n <= (u32::MAX as f64) && n.fract() == 0.0 =>
                                    {
                                        Some((d.re.clone(), d.f, *n as usize, n_caps))
                                    }
                                    _ => None,
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((re, f, li, n_caps)) = fast {
            let uses_last = f.global || f.sticky;
            let start = if uses_last { li } else { 0 };
            let input = s.as_slice();
            if start > input.len() {
                if uses_last {
                    set_last_index_slot0(self, ro, 0);
                }
                return Ok(Value::Null);
            }
            let mut caps = [None; 16];
            let matched = if f.sticky {
                re.match_at_into(input, start, &mut caps[..n_caps])
            } else {
                re.find_from_into(input, start, &mut caps[..n_caps])
            };
            match matched {
                Err(MatchError::StepLimit) => {
                    return Err(self.range_error("Regular expression too complex (backtracking limit exceeded)"));
                }
                Ok(false) => {
                    if uses_last {
                        set_last_index_slot0(self, ro, 0);
                    }
                    return Ok(Value::Null);
                }
                Ok(true) => {
                    let (ms, me) = caps[0].unwrap_or((start, start));
                    caps[0] = Some((ms, me));
                    if uses_last {
                        set_last_index_slot0(self, ro, me);
                    }
                    record_last_match(self, s, &caps[..n_caps]);
                    return Ok(Value::Object(self.match_object(&re, s, &caps[..n_caps], ro)));
                }
            }
        }
        match self.regexp_builtin_match(ro, s)? {
            Some((re, caps)) => Ok(Value::Object(self.match_object(&re, s, &caps, ro))),
            None => Ok(Value::Null),
        }
    }

    /// RegExpBuiltinExec up to the match (lastIndex read and updated): the
    /// capture positions, without the result object.
    fn regexp_builtin_match(&mut self, ro: ObjId, s: &JsStr) -> Result<Option<(Rc<Regex>, Captures)>, Value> {
        let (re, f, fast_li) = {
            let ro_obj = self.heap.get(ro);
            let (re, f) = match &ro_obj.kind {
                Kind::RegExp(d) => (d.re.clone(), d.f),
                _ => return Err(self.type_error("RegExp.prototype.exec called on incompatible receiver")),
            };
            let fast_li = if !ro_obj.has_host_hooks {
                if let Some((sh, vals)) = ro_obj.props.shaped_vals() {
                    if sh.len() == 1 && sh.keys()[0] == PropKey::Atom(atoms::LAST_INDEX) {
                        match vals.first() {
                            Some(Prop { slot: Slot::Data(Value::Number(n)), flags })
                                if (*flags & W) != 0 && *n >= 0.0 && n.fract() == 0.0 =>
                            {
                                Some(*n)
                            }
                            _ => None,
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            (re, f, fast_li)
        };
        let (li, fast_li_slot0) = match fast_li {
            Some(n) => (n, true),
            None => {
                let li = self.get_o(ro, PropKey::Atom(atoms::LAST_INDEX))?;
                let li = match li {
                    Value::Number(n) if n >= 0.0 && n.fract() == 0.0 => n,
                    other => self.to_length(&other)?,
                };
                (li, false)
            }
        };
        let uses_last = f.global || f.sticky;
        let start = if uses_last { li } else { 0.0 };
        let input = s.as_slice();
        if start > input.len() as f64 {
            if uses_last {
                if fast_li_slot0 {
                    if let Some(Prop { slot: Slot::Data(slot), .. }) = self.heap.get_mut(ro).props.shaped_slot_mut(0) {
                        *slot = Value::Number(0.0);
                    }
                } else {
                    self.set_o(ro, PropKey::Atom(atoms::LAST_INDEX), Value::Number(0.0))?;
                }
            }
            return Ok(None);
        }
        let start = start as usize;
        let m = if f.sticky { re.match_at(input, start) } else { re.find_from(input, start) };
        let mut caps = match m {
            Err(MatchError::StepLimit) => return Err(self.range_error("Regular expression too complex (backtracking limit exceeded)")),
            Ok(None) => {
                if uses_last {
                    if fast_li_slot0 {
                        if let Some(Prop { slot: Slot::Data(slot), .. }) = self.heap.get_mut(ro).props.shaped_slot_mut(0) {
                            *slot = Value::Number(0.0);
                        }
                    } else {
                        self.set_o(ro, PropKey::Atom(atoms::LAST_INDEX), Value::Number(0.0))?;
                    }
                }
                return Ok(None);
            }
            Ok(Some(c)) => c,
        };
        let (ms, me) = caps.first().copied().flatten().unwrap_or((start, start));
        match caps.first_mut() {
            Some(whole) => *whole = Some((ms, me)),
            None => caps.push(Some((ms, me))),
        }
        if uses_last {
            if fast_li_slot0 {
                if let Some(Prop { slot: Slot::Data(slot), .. }) = self.heap.get_mut(ro).props.shaped_slot_mut(0) {
                    *slot = Value::Number(me as f64);
                }
            } else {
                self.set_o(ro, PropKey::Atom(atoms::LAST_INDEX), Value::Number(me as f64))?;
            }
        }
        let mut first = [None; 10];
        for (slot, c) in first.iter_mut().zip(&caps) {
            *slot = *c;
        }
        self.last_match = Some((s.clone(), first, caps.len()));
        Ok(Some((re, caps)))
    }

    /// The array RegExpBuiltinExec returns for a match: the captures, with
    /// `index`, `input`, `groups` and (with the d flag) `indices`.
    fn match_object(&mut self, re: &Regex, s: &JsStr, caps: &[Option<(usize, usize)>], ro: ObjId) -> ObjId {
        let f = match &self.heap.get(ro).kind {
            Kind::RegExp(d) => d.f,
            _ => Flags::default(),
        };
        let input = s.as_slice();
        let ms = caps[0].map_or(0, |(a, _)| a);
        let names = re.group_names();
        let a = if names.is_empty() {
            let mut elems = self.heap.take_array_elems();
            elems.reserve(caps.len());
            for c in caps {
                elems.push(Some(match c {
                    Some((a, b)) => {
                        let sl = &input[*a..*b];
                        if sl.len() == 1 && (sl[0] as usize) < self.char_strs.len() {
                            Value::String(self.char_strs[sl[0] as usize].clone())
                        } else if sl.is_empty() {
                            Value::String(self.interner.get(atoms::EMPTY).clone())
                        } else {
                            Value::String(JsStr::from_slice(sl))
                        }
                    }
                    None => Value::Undefined,
                }));
            }
            let len = elems.len() as u32;
            let ap = self.intr.array_proto;
            let shape = self
                .match_shape
                .get_or_insert_with(|| {
                    Shape::of(&[
                        PropKey::Atom(atoms::INDEX),
                        PropKey::Atom(atoms::INPUT),
                        PropKey::Atom(atoms::GROUPS),
                    ])
                })
                .clone();
            self.heap.alloc_array_shaped3(
                ap,
                elems,
                len,
                shape,
                Prop::data(Value::Number(ms as f64), WEC),
                Prop::data(Value::String(s.clone()), WEC),
                Prop::data(Value::Undefined, WEC),
            )
        } else {
            let mut items = Vec::with_capacity(caps.len());
            for c in caps {
                items.push(match c {
                    Some((a, b)) => Value::String(JsStr::from_slice(&input[*a..*b])),
                    None => Value::Undefined,
                });
            }
            let a = self.new_array_from(items.clone());
            let g = self.new_object_with_proto(None);
            for (name, idx) in names {
                let k = self.interner.key(&JsStr::from_slice(name));
                let v = items.get(*idx).cloned().unwrap_or(Value::Undefined);
                // Duplicate names: keep the participating one.
                if v.is_undefined() && self.heap.get(g).props.contains(k) {
                    continue;
                }
                self.raw_set(g, k, v, WEC);
            }
            let shape = self
                .match_shape
                .get_or_insert_with(|| {
                    Shape::of(&[
                        PropKey::Atom(atoms::INDEX),
                        PropKey::Atom(atoms::INPUT),
                        PropKey::Atom(atoms::GROUPS),
                    ])
                })
                .clone();
            self.heap.get_mut(a).props.init_shaped3(
                shape,
                Prop::data(Value::Number(ms as f64), WEC),
                Prop::data(Value::String(s.clone()), WEC),
                Prop::data(Value::Object(g), WEC),
            );
            a
        };
        if f.has_indices {
            let mut pairs = Vec::with_capacity(caps.len());
            for c in caps {
                pairs.push(match c {
                    Some((x, y)) => Value::Object(self.new_array_from(vec![Value::Number(*x as f64), Value::Number(*y as f64)])),
                    None => Value::Undefined,
                });
            }
            let ia = self.new_array_from(pairs.clone());
            let igroups = if names.is_empty() {
                Value::Undefined
            } else {
                let g = self.new_object_with_proto(None);
                for (name, idx) in names {
                    let k = self.interner.key(&JsStr::from_slice(name));
                    let v = pairs.get(*idx).cloned().unwrap_or(Value::Undefined);
                    if v.is_undefined() && self.heap.get(g).props.contains(k) {
                        continue;
                    }
                    self.raw_set(g, k, v, WEC);
                }
                Value::Object(g)
            };
            self.raw_set(ia, PropKey::Atom(atoms::GROUPS), igroups, WEC);
            self.raw_set(a, PropKey::Atom(atoms::INDICES), Value::Object(ia), WEC);
        }
        a
    }

    /// Fast direct step for `IterState::RegExp` (`matchAll`) without allocating `{ value, done }`
    /// or invoking `exec` via `call_value`.
    /// Returns `Ok(None)` if a custom `exec`/exotic `RegExp` requires the general iterator path,
    /// `Ok(Some(None))` when exhausted, or `Ok(Some(Some(match_obj)))` on match.
    pub(crate) fn regexp_iter_fast_step(&mut self, io: ObjId) -> Result<Option<Option<Value>>, Value> {
        let (ro, s, global, unicode) = match &self.heap.get(io).kind {
            Kind::Iter(st) => match &**st {
                IterState::RegExp { done: true, .. } => return Ok(Some(None)),
                IterState::RegExp { re: Value::Object(ro), s, global, unicode, done: false } => (*ro, s.clone(), *global, *unicode),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        // Verify plain RegExp using built-in `exec` and a plain writable numeric `lastIndex`.
        let rp = self.intr.regexp_proto;
        let rp_obj = self.heap.get(rp);
        if rp_obj.has_host_hooks
            || !matches!(rp_obj.props.get(PropKey::Atom(atoms::EXEC)), Some(Prop { slot: Slot::Data(Value::Object(eo)), .. }) if *eo == self.intr.regexp_exec)
        {
            return Ok(None);
        }
        let (re_ptr, f, li_val, fast_li_slot0) = {
            let ro_obj = self.heap.get(ro);
            if ro_obj.proto != Some(rp) || ro_obj.has_host_hooks {
                return Ok(None);
            }
            let Kind::RegExp(d) = &ro_obj.kind else { return Ok(None) };
            if d.re.ngroups() + 1 > 16 {
                return Ok(None);
            }
            // Fast path: standard RegExp with single-key shape `[LAST_INDEX]` (no `exec` own prop).
            let (li_prop, slot0) = if let Some((sh, vals)) = ro_obj.props.shaped_vals() {
                if sh.len() == 1 && sh.keys()[0] == PropKey::Atom(atoms::LAST_INDEX) {
                    (vals.first(), true)
                } else {
                    if ro_obj.props.contains(PropKey::Atom(atoms::EXEC)) {
                        return Ok(None);
                    }
                    (ro_obj.props.get(PropKey::Atom(atoms::LAST_INDEX)), false)
                }
            } else {
                if ro_obj.props.contains(PropKey::Atom(atoms::EXEC)) {
                    return Ok(None);
                }
                (ro_obj.props.get(PropKey::Atom(atoms::LAST_INDEX)), false)
            };
            let li = match li_prop {
                Some(Prop { slot: Slot::Data(Value::Number(n)), flags }) if (*flags & W) != 0 && *n >= 0.0 && *n <= (u32::MAX as f64) && n.fract() == 0.0 => *n as usize,
                _ => return Ok(None),
            };
            (Rc::as_ptr(&d.re), d.f, li, slot0)
        };
        let uses_last = f.global || f.sticky;
        let start = if uses_last { li_val } else { 0 };
        let input = s.as_slice();
        let set_last_index = |rt: &mut Runtime, v: usize| {
            let slot_opt = if fast_li_slot0 {
                rt.heap.get_mut(ro).props.shaped_slot_mut(0)
            } else {
                rt.heap.get_mut(ro).props.get_mut(PropKey::Atom(atoms::LAST_INDEX))
            };
            if let Some(Prop { slot: Slot::Data(slot), .. }) = slot_opt {
                *slot = Value::Number(v as f64);
            }
        };
        let set_done = |rt: &mut Runtime| {
            if let Kind::Iter(st) = &mut rt.heap.get_mut(io).kind {
                if let IterState::RegExp { done, .. } = &mut **st {
                    *done = true;
                }
            }
        };
        if start > input.len() {
            if uses_last {
                set_last_index(self, 0);
            }
            set_done(self);
            return Ok(Some(None));
        }
        // SAFETY: `ro` stays alive and unmodified in `self.heap` while matching (no JS runs here).
        let re: &Regex = unsafe { &*re_ptr };
        let n_caps = re.ngroups() + 1;
        let mut caps = [None; 16];
        let matched = if f.sticky {
            re.match_at_into(input, start, &mut caps[..n_caps])
        } else {
            re.find_from_into(input, start, &mut caps[..n_caps])
        };
        match matched {
            Err(MatchError::StepLimit) => return Err(self.range_error("Regular expression too complex (backtracking limit exceeded)")),
            Ok(false) => {
                if uses_last {
                    set_last_index(self, 0);
                }
                set_done(self);
                return Ok(Some(None));
            }
            Ok(true) => {}
        }
        let (ms, me) = caps[0].unwrap_or((start, start));
        caps[0] = Some((ms, me));
        if uses_last {
            let next_li = if global && ms == me { advance_index(&s, me, unicode) } else { me };
            set_last_index(self, next_li);
        }
        if !global {
            set_done(self);
        }
        let mut first = [None; 10];
        for (slot, c) in first.iter_mut().zip(&caps[..n_caps]) {
            *slot = *c;
        }
        match &mut self.last_match {
            Some((prev_s, prev_first, prev_n)) if prev_s.ptr_eq(&s) => {
                *prev_first = first;
                *prev_n = n_caps;
            }
            slot => *slot = Some((s.clone(), first, n_caps)),
        }
        let mo = self.match_object(re, &s, &caps[..n_caps], ro);
        Ok(Some(Some(Value::Object(mo))))
    }

    /// RegExpExec (§22.2.7.1): honours a user-defined `exec`.
    pub(crate) fn regexp_exec_generic(&mut self, re: &Value, s: &JsStr) -> Result<Value, Value> {
        Ok(match self.regexp_exec_any(re, s)? {
            Exec::Fail => Value::Null,
            Exec::Builtin(ro, r, caps) => Value::Object(self.match_object(&r, s, &caps, ro)),
            Exec::Object(v) => v,
        })
    }

    /// RegExpExec, leaving a match of the built-in exec as positions: its
    /// result object is not seen by anyone until it is made, so callers that
    /// only want the matched text (test, replace, match) need not make it.
    fn regexp_exec_any(&mut self, re: &Value, s: &JsStr) -> Result<Exec, Value> {
        let ro = match re {
            Value::Object(o) => *o,
            _ => return Err(self.type_error("RegExp method called on incompatible receiver")),
        };
        let exec = self.get_o(ro, PropKey::Atom(atoms::EXEC))?;
        if let Value::Object(eo) = &exec {
            if *eo != self.intr.regexp_exec && self.is_callable(&exec) {
                let r = self.call_value(&exec, re, &[Value::String(s.clone())])?;
                if !r.is_object() && !r.is_null() {
                    return Err(self.type_error("exec result must be an object or null"));
                }
                return Ok(if r.is_null() { Exec::Fail } else { Exec::Object(r) });
            }
        } else if self.is_callable(&exec) {
            let r = self.call_value(&exec, re, &[Value::String(s.clone())])?;
            return Ok(if r.is_null() { Exec::Fail } else { Exec::Object(r) });
        }
        Ok(match self.regexp_builtin_match(ro, s)? {
            Some((r, caps)) => Exec::Builtin(ro, r, caps),
            None => Exec::Fail,
        })
    }

    /// IsRegExp (§7.2.8).
    pub(crate) fn is_regexp(&mut self, v: &Value) -> Result<bool, Value> {
        let o = match v {
            Value::Object(o) => *o,
            _ => return Ok(false),
        };
        let m = self.get_o(o, PropKey::Sym(sym::MATCH))?;
        if !m.is_undefined() {
            return Ok(self.to_boolean(&m));
        }
        Ok(matches!(self.heap.get(o).kind, Kind::RegExp(_)))
    }
}

fn regexp_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let pattern = arg(args, 0);
    let flags = arg(args, 1);
    let pattern_is_regexp = rt.is_regexp(&pattern)?;
    let nt = rt.new_target.clone();
    if nt.is_undefined() && pattern_is_regexp && flags.is_undefined() {
        if let Value::Object(po) = &pattern {
            let c = rt.get_o(*po, PropKey::Atom(atoms::CONSTRUCTOR))?;
            if matches!(c, Value::Object(c) if c == rt.intr.regexp_ctor) {
                return Ok(pattern);
            }
        }
    }
    let (p, f) = if let Some((po, _, _)) = rt.regexp_data(&pattern) {
        let (src, fl) = match &rt.heap.get(po).kind {
            Kind::RegExp(d) => (d.source.clone(), d.flags.clone()),
            _ => (JsStr::empty(), JsStr::empty()),
        };
        (Value::String(src), if flags.is_undefined() { Value::String(fl) } else { flags })
    } else if pattern_is_regexp {
        let po = pattern.as_object().unwrap_or_default();
        let src = rt.get_o(po, PropKey::Atom(atoms::SOURCE))?;
        let fl = if flags.is_undefined() { rt.get_o(po, PropKey::Atom(atoms::FLAGS))? } else { flags };
        (src, fl)
    } else {
        (pattern, flags)
    };
    let ps = if p.is_undefined() { JsStr::empty() } else { rt.to_js_string(&p)? };
    let fs = if f.is_undefined() { JsStr::empty() } else { rt.to_js_string(&f)? };
    let proto = rt.proto_for_new(rt.intr.regexp_proto)?;
    Ok(Value::Object(rt.regexp_create(&ps, &fs, proto)?))
}

fn compile(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let ro = match rt.regexp_data(this) {
        Some((o, _, _)) => o,
        None => return Err(rt.type_error("RegExp.prototype.compile called on incompatible receiver")),
    };
    let pattern = arg(args, 0);
    let flags = arg(args, 1);
    let (ps, fs) = if let Some((po, _, _)) = rt.regexp_data(&pattern) {
        if !flags.is_undefined() {
            return Err(rt.type_error("Invalid flags"));
        }
        match &rt.heap.get(po).kind {
            Kind::RegExp(d) => (d.source.clone(), d.flags.clone()),
            _ => (JsStr::empty(), JsStr::empty()),
        }
    } else {
        let ps = if pattern.is_undefined() { JsStr::empty() } else { rt.to_js_string(&pattern)? };
        let fs = if flags.is_undefined() { JsStr::empty() } else { rt.to_js_string(&flags)? };
        (ps, fs)
    };
    let (re, f) = rt.compile_regex(&ps, &fs)?;
    if let Kind::RegExp(d) = &mut rt.heap.get_mut(ro).kind {
        d.source = ps;
        d.flags = fs;
        d.re = re;
        d.f = f;
    }
    rt.set_o(ro, PropKey::Atom(atoms::LAST_INDEX), Value::Number(0.0))?;
    Ok(this.clone())
}

fn exec(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let ro = match rt.regexp_data(this) {
        Some((o, _, _)) => o,
        None => return Err(rt.type_error("RegExp.prototype.exec called on incompatible receiver")),
    };
    let s = rt.to_js_string(&arg(args, 0))?;
    rt.regexp_builtin_exec(ro, &s)
}

fn test(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let ro = match this {
        Value::Object(o) => *o,
        _ => return Err(rt.type_error("RegExp.prototype.test called on incompatible receiver")),
    };
    let s = rt.to_js_string(&arg(args, 0))?;
    if let Some((re, f, li)) = plain_builtin_regexp(rt, ro) {
        let uses_last = f.global || f.sticky;
        let start = if uses_last { li } else { 0 };
        let input = s.as_slice();
        if start > input.len() {
            if uses_last {
                set_last_index_slot0(rt, ro, 0);
            }
            return Ok(Value::Bool(false));
        }
        let n_caps = re.ngroups() + 1;
        let mut caps = [None; 16];
        let matched = if f.sticky {
            re.match_at_into(input, start, &mut caps[..n_caps])
        } else {
            re.find_from_into(input, start, &mut caps[..n_caps])
        };
        match matched {
            Err(MatchError::StepLimit) => {
                return Err(rt.range_error("Regular expression too complex (backtracking limit exceeded)"));
            }
            Ok(false) => {
                if uses_last {
                    set_last_index_slot0(rt, ro, 0);
                }
                return Ok(Value::Bool(false));
            }
            Ok(true) => {
                let (ms, me) = caps[0].unwrap_or((start, start));
                caps[0] = Some((ms, me));
                if uses_last {
                    set_last_index_slot0(rt, ro, me);
                }
                record_last_match(rt, &s, &caps[..n_caps]);
                return Ok(Value::Bool(true));
            }
        }
    }
    let r = rt.regexp_exec_any(this, &s)?;
    Ok(Value::Bool(!matches!(r, Exec::Fail)))
}

fn to_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = match this {
        Value::Object(o) => *o,
        _ => return Err(rt.type_error("RegExp.prototype.toString called on incompatible receiver")),
    };
    let p = rt.get_o(o, PropKey::Atom(atoms::SOURCE))?;
    let p = rt.to_js_string(&p)?;
    let f = rt.get_o(o, PropKey::Atom(atoms::FLAGS))?;
    let f = rt.to_js_string(&f)?;
    Ok(Value::str(&format!("/{}/{}", p, f)))
}

/// EscapeRegExpPattern (§22.2.6.13.1).
fn escape_source(src: &JsStr) -> JsStr {
    let u = src.as_slice();
    if u.is_empty() {
        return JsStr::new("(?:)");
    }
    let mut out = Vec::with_capacity(u.len());
    let mut in_class = false;
    let mut i = 0;
    while i < u.len() {
        let c = u[i];
        if c == b'\\' as u16 {
            out.push(c);
            i += 1;
            if i < u.len() {
                match u[i] {
                    10 => out.push(b'n' as u16),
                    13 => out.push(b'r' as u16),
                    x => out.push(x),
                }
            }
        } else {
            match c {
                0x5B => {
                    in_class = true;
                    out.push(c);
                }
                0x5D => {
                    in_class = false;
                    out.push(c);
                }
                0x2F if !in_class => out.extend_from_slice(&[b'\\' as u16, b'/' as u16]),
                10 => out.extend_from_slice(&[b'\\' as u16, b'n' as u16]),
                13 => out.extend_from_slice(&[b'\\' as u16, b'r' as u16]),
                0x2028 => out.extend("\\u2028".encode_utf16()),
                0x2029 => out.extend("\\u2029".encode_utf16()),
                _ => out.push(c),
            }
        }
        i += 1;
    }
    JsStr::from_units(out)
}

fn source(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    match this {
        Value::Object(o) => match &rt.heap.get(*o).kind {
            Kind::RegExp(d) => Ok(Value::String(escape_source(&d.source))),
            _ if *o == rt.intr.regexp_proto => Ok(Value::str("(?:)")),
            _ => Err(rt.type_error("RegExp.prototype.source getter called on non-RegExp object")),
        },
        _ => Err(rt.type_error("RegExp.prototype.source getter called on non-object")),
    }
}

fn flags(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = match this {
        Value::Object(o) => *o,
        _ => return Err(rt.type_error("RegExp.prototype.flags getter called on non-object")),
    };
    if let Some(f) = builtin_flags(rt, o) {
        return Ok(Value::String(flags_string(&f)));
    }
    let mut s = String::new();
    for (name, ch) in [("hasIndices", 'd'), ("global", 'g'), ("ignoreCase", 'i'), ("multiline", 'm'), ("dotAll", 's'), ("unicode", 'u'), ("unicodeSets", 'v'), ("sticky", 'y')] {
        let v = rt.get_str(o, name)?;
        if rt.to_boolean(&v) {
            s.push(ch);
        }
    }
    Ok(Value::str(&s))
}

fn flag(rt: &mut Runtime, this: &Value, pick: fn(&Flags) -> bool) -> R {
    match this {
        Value::Object(o) => match &rt.heap.get(*o).kind {
            Kind::RegExp(d) => Ok(Value::Bool(pick(&d.f))),
            _ if *o == rt.intr.regexp_proto => Ok(Value::Undefined),
            _ => Err(rt.type_error("RegExp flag getter called on non-RegExp object")),
        },
        _ => Err(rt.type_error("RegExp flag getter called on non-object")),
    }
}
fn flag_global(rt: &mut Runtime, this: &Value, _a: &[Value]) -> R {
    flag(rt, this, |f| f.global)
}
fn flag_ignore_case(rt: &mut Runtime, this: &Value, _a: &[Value]) -> R {
    flag(rt, this, |f| f.ignore_case)
}
fn flag_multiline(rt: &mut Runtime, this: &Value, _a: &[Value]) -> R {
    flag(rt, this, |f| f.multiline)
}
fn flag_dot_all(rt: &mut Runtime, this: &Value, _a: &[Value]) -> R {
    flag(rt, this, |f| f.dot_all)
}
fn flag_unicode(rt: &mut Runtime, this: &Value, _a: &[Value]) -> R {
    flag(rt, this, |f| f.unicode)
}
fn flag_unicode_sets(rt: &mut Runtime, this: &Value, _a: &[Value]) -> R {
    flag(rt, this, |f| f.unicode_sets)
}
fn flag_sticky(rt: &mut Runtime, this: &Value, _a: &[Value]) -> R {
    flag(rt, this, |f| f.sticky)
}
fn flag_has_indices(rt: &mut Runtime, this: &Value, _a: &[Value]) -> R {
    flag(rt, this, |f| f.has_indices)
}

/// RegExp.escape (ES2025 §22.2.5.1).
fn regexp_escape(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let s = match arg(args, 0) {
        Value::String(s) => s,
        _ => return Err(rt.type_error("RegExp.escape requires a string")),
    };
    let units = s.as_slice();
    let mut out: Vec<u16> = Vec::with_capacity(units.len() * 2);
    let push_str = |out: &mut Vec<u16>, t: &str| out.extend(t.encode_utf16());
    let mut i = 0;
    while i < units.len() {
        let u = units[i] as u32;
        // Code point (pairs combined; lone surrogates stay as they are).
        let (c, n) = if (0xD800..0xDC00).contains(&u) && i + 1 < units.len() && (0xDC00..0xE000).contains(&(units[i + 1] as u32)) {
            (0x10000 + ((u - 0xD800) << 10) + (units[i + 1] as u32 - 0xDC00), 2)
        } else {
            (u, 1)
        };
        let ch = char::from_u32(c);
        if i == 0 && ch.is_some_and(|x| x.is_ascii_alphanumeric()) {
            push_str(&mut out, &format!("\\x{:02x}", c));
        } else if ch.is_some_and(|x| "^$\\.*+?()[]{}|/".contains(x)) {
            out.push(b'\\' as u16);
            out.push(c as u16);
        } else if let Some(e) = match c {
            9 => Some("\\t"),
            10 => Some("\\n"),
            11 => Some("\\v"),
            12 => Some("\\f"),
            13 => Some("\\r"),
            _ => None,
        } {
            push_str(&mut out, e);
        } else if ch.is_some_and(|x| ",-=<>#&!%:;@~'`\"".contains(x))
            || matches!(c, 0x20 | 0xA0 | 0x1680 | 0x2000..=0x200A | 0x2028 | 0x2029 | 0x202F | 0x205F | 0x3000 | 0xFEFF)
            || (0xD800..0xE000).contains(&c)
        {
            if c <= 0xFF {
                push_str(&mut out, &format!("\\x{:02x}", c));
            } else {
                for k in 0..n {
                    push_str(&mut out, &format!("\\u{:04x}", units[i + k]));
                }
            }
        } else {
            out.extend_from_slice(&units[i..i + n]);
        }
        i += n;
    }
    Ok(Value::String(JsStr::from_units(out)))
}

fn this_obj(rt: &mut Runtime, this: &Value) -> Result<ObjId, Value> {
    match this {
        Value::Object(o) => Ok(*o),
        _ => Err(rt.type_error("RegExp method called on incompatible receiver")),
    }
}

/// `flags` and the getters it reads, in its order (§22.2.6.4).
const FLAG_GETTERS: [crate::value::Atom; 9] = [
    atoms::FLAGS,
    atoms::HAS_INDICES,
    atoms::GLOBAL,
    atoms::IGNORE_CASE,
    atoms::MULTILINE,
    atoms::DOT_ALL,
    atoms::UNICODE,
    atoms::UNICODE_SETS,
    atoms::STICKY,
];

/// The flags of a plain RegExp whose `flags` and flag getters are still
/// the built-in ones (nothing on the object or RegExp.prototype shadows or
/// replaces them): reading them then has no observable steps, so replace,
/// split and match need not call nine getters each time (a few µs).
fn builtin_flags(rt: &Runtime, o: ObjId) -> Option<Flags> {
    let obj = rt.heap.get(o);
    let Kind::RegExp(d) = &obj.kind else { return None };
    // Its only own property is lastIndex.
    if obj.proto != Some(rt.intr.regexp_proto) || obj.props.len() != 1 {
        return None;
    }
    let rp_obj = rt.heap.get(rt.intr.regexp_proto);
    let proto = &rp_obj.props;
    let key = (rt as *const Runtime as usize, rt.intr.regexp_proto.0, rt.heap.proto_epoch, proto.token());
    if rp_obj.is_proto && REGEXP_PROTO_FLAGS_OK.with(|c| c.get() == key) {
        return Some(d.f);
    }
    for (k, &getter) in FLAG_GETTERS.iter().zip(&rt.intr.regexp_flag_getters) {
        match proto.get(PropKey::Atom(*k)) {
            Some(Prop { slot: Slot::Accessor { get: Some(g), .. }, .. }) if *g == getter => {}
            _ => return None,
        }
    }
    if rp_obj.is_proto {
        REGEXP_PROTO_FLAGS_OK.with(|c| c.set(key));
    }
    Some(d.f)
}

/// The `flags` string for `f`, letters in the getter's order.
#[inline]
fn flags_string(f: &Flags) -> JsStr {
    FLAGS_STRS.with(|t| t[flags_bits(f)].clone())
}

fn get_flags_str(rt: &mut Runtime, o: ObjId) -> Result<JsStr, Value> {
    if let Some(f) = builtin_flags(rt, o) {
        return Ok(flags_string(&f));
    }
    let f = rt.get_o(o, PropKey::Atom(atoms::FLAGS))?;
    rt.to_js_string(&f)
}

/// ToString(Get(result, "0")) of an exec result; None when there is no
/// match (or the result is not an object).
fn matched_text(rt: &mut Runtime, r: &Exec, s: &JsStr) -> Result<Option<JsStr>, Value> {
    match r {
        Exec::Builtin(_, _, caps) => Ok(caps[0].map(|(a, b)| slice_to_js_str(rt, &s.as_slice()[a..b]))),
        Exec::Object(Value::Object(mo)) => {
            let m0 = rt.get_o(*mo, PropKey::Index(0))?;
            Ok(Some(rt.to_js_string(&m0)?))
        }
        _ => Ok(None),
    }
}

/// Verifies `ro` is a plain built-in `RegExp` whose `RegExp.prototype.exec` is
/// untouched, whose sole own property is a writable integer `lastIndex` in slot 0,
/// and which has at most 15 capture groups (fits in a stack `[Option<(usize, usize)>; 16]`).
#[inline]
fn plain_builtin_regexp(rt: &Runtime, ro: ObjId) -> Option<(Rc<Regex>, Flags, usize)> {
    let rp = rt.intr.regexp_proto;
    let rp_obj = rt.heap.get(rp);
    if rp_obj.has_host_hooks
        || !matches!(
            rp_obj.props.get(PropKey::Atom(atoms::EXEC)),
            Some(Prop { slot: Slot::Data(Value::Object(eo)), .. }) if *eo == rt.intr.regexp_exec
        )
    {
        return None;
    }
    let ro_obj = rt.heap.get(ro);
    if ro_obj.proto != Some(rp) || ro_obj.has_host_hooks {
        return None;
    }
    let Kind::RegExp(d) = &ro_obj.kind else { return None };
    if d.re.ngroups() + 1 > 16 {
        return None;
    }
    let (sh, vals) = ro_obj.props.shaped_vals()?;
    if sh.len() != 1 || sh.keys()[0] != PropKey::Atom(atoms::LAST_INDEX) {
        return None;
    }
    match vals.first() {
        Some(Prop { slot: Slot::Data(Value::Number(n)), flags })
            if (*flags & W) != 0 && *n >= 0.0 && *n <= (u32::MAX as f64) && n.fract() == 0.0 =>
        {
            Some((d.re.clone(), d.f, *n as usize))
        }
        _ => None,
    }
}

#[inline(always)]
fn set_last_index_slot0(rt: &mut Runtime, ro: ObjId, v: usize) {
    if let Some(Prop { slot: Slot::Data(slot), .. }) = rt.heap.get_mut(ro).props.shaped_slot_mut(0) {
        *slot = Value::Number(v as f64);
    }
}

#[inline]
fn record_last_match(rt: &mut Runtime, s: &JsStr, caps: &[Option<(usize, usize)>]) {
    let mut first = [None; 10];
    for (slot, c) in first.iter_mut().zip(caps) {
        *slot = *c;
    }
    let n = caps.len();
    match &mut rt.last_match {
        Some((prev_s, prev_first, prev_n)) if prev_s.ptr_eq(s) => {
            *prev_first = first;
            *prev_n = n;
        }
        slot => *slot = Some((s.clone(), first, n)),
    }
}

#[inline(always)]
fn record_last_match_1(rt: &mut Runtime, s: &JsStr, m0: (usize, usize)) {
    match &mut rt.last_match {
        Some((prev_s, prev_first, prev_n)) => {
            if !prev_s.ptr_eq(s) {
                *prev_s = s.clone();
            }
            prev_first[0] = Some(m0);
            let old_n = (*prev_n).min(10);
            if old_n > 1 {
                for slot in &mut prev_first[1..old_n] {
                    *slot = None;
                }
            }
            *prev_n = 1;
        }
        slot => {
            let mut first = [None; 10];
            first[0] = Some(m0);
            *slot = Some((s.clone(), first, 1));
        }
    }
}

#[inline(always)]
fn record_last_match_2(rt: &mut Runtime, s: &JsStr, m0: (usize, usize), m1: (usize, usize)) {
    match &mut rt.last_match {
        Some((prev_s, prev_first, prev_n)) => {
            if !prev_s.ptr_eq(s) {
                *prev_s = s.clone();
            }
            prev_first[0] = Some(m0);
            prev_first[1] = Some(m1);
            let old_n = (*prev_n).min(10);
            if old_n > 2 {
                for slot in &mut prev_first[2..old_n] {
                    *slot = None;
                }
            }
            *prev_n = 2;
        }
        slot => {
            let mut first = [None; 10];
            first[0] = Some(m0);
            first[1] = Some(m1);
            *slot = Some((s.clone(), first, 2));
        }
    }
}

enum OutUnits {
    Stack([std::mem::MaybeUninit<u16>; 128], usize),
    Heap(Vec<u16>),
}

impl OutUnits {
    #[inline(always)]
    fn new() -> Self {
        Self::Stack([const { std::mem::MaybeUninit::uninit() }; 128], 0)
    }
    #[inline(always)]
    fn push_unit(&mut self, u: u16) {
        match self {
            Self::Stack(buf, len) if *len < buf.len() => {
                buf[*len].write(u);
                *len += 1;
            }
            Self::Stack(buf, len) => {
                let mut v = Vec::with_capacity(256);
                // SAFETY: `buf[..*len]` has been initialized by prior writes.
                let init = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u16, *len) };
                v.extend_from_slice(init);
                v.push(u);
                *self = Self::Heap(v);
            }
            Self::Heap(v) => v.push(u),
        }
    }
    #[inline(always)]
    fn extend_from_slice(&mut self, sl: &[u16]) {
        if sl.is_empty() {
            return;
        }
        match self {
            Self::Stack(buf, len) if *len + sl.len() <= buf.len() => {
                // SAFETY: `*len + sl.len() <= 128`, non-overlapping stack buffer and input slice.
                unsafe {
                    std::ptr::copy_nonoverlapping(sl.as_ptr(), buf.as_mut_ptr().add(*len) as *mut u16, sl.len());
                }
                *len += sl.len();
            }
            Self::Stack(buf, len) => {
                let mut v = Vec::with_capacity((*len + sl.len()).max(256));
                // SAFETY: `buf[..*len]` has been initialized by prior writes.
                let init = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u16, *len) };
                v.extend_from_slice(init);
                v.extend_from_slice(sl);
                *self = Self::Heap(v);
            }
            Self::Heap(v) => v.extend_from_slice(sl),
        }
    }
    #[inline(always)]
    fn into_js_str(self) -> JsStr {
        match self {
            Self::Stack(buf, len) => {
                // SAFETY: `buf[..len]` has been initialized by prior writes.
                let init = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u16, len) };
                JsStr::from_slice(init)
            }
            Self::Heap(v) => JsStr::from_units(v),
        }
    }
}

/// Appends ECMA-262 §22.1.3.19.1 `GetSubstitution` directly from capture spans
/// (when there are no named groups), avoiding intermediate `Vec<Value>` and `JsStr` allocations.
fn append_substitution_caps(
    out: &mut OutUnits,
    su: &[u16],
    ms: usize,
    me: usize,
    caps: &[Option<(usize, usize)>],
    r: &[u16],
) {
    let m = caps.len().saturating_sub(1);
    let tail_pos = me.min(su.len());
    let mut i = 0;
    while i < r.len() {
        let c = r[i];
        if c != b'$' as u16 || i + 1 >= r.len() {
            out.push_unit(c);
            i += 1;
            continue;
        }
        let n = r[i + 1];
        match n {
            0x24 => {
                out.push_unit(0x24);
                i += 2;
            }
            0x26 => {
                out.extend_from_slice(&su[ms..me]);
                i += 2;
            }
            0x60 => {
                out.extend_from_slice(&su[..ms.min(su.len())]);
                i += 2;
            }
            0x27 => {
                out.extend_from_slice(&su[tail_pos..]);
                i += 2;
            }
            0x30..=0x39 => {
                let d1 = (n - 0x30) as usize;
                let mut idx = d1;
                let mut used = 2;
                if i + 2 < r.len() && (0x30..=0x39).contains(&r[i + 2]) {
                    let two = d1 * 10 + (r[i + 2] - 0x30) as usize;
                    if two >= 1 && two <= m {
                        idx = two;
                        used = 3;
                    }
                }
                if idx >= 1 && idx <= m {
                    if let Some(Some((a, b))) = caps.get(idx) {
                        out.extend_from_slice(&su[*a..*b]);
                    }
                    i += used;
                } else {
                    out.push_unit(c);
                    i += 1;
                }
            }
            _ => {
                out.push_unit(c);
                i += 1;
            }
        }
    }
}

fn sym_match(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let ro = this_obj(rt, this)?;
    let s = rt.to_js_string(&arg(args, 0))?;
    let bf = builtin_flags(rt, ro);
    let (global, unicode) = if let Some(f) = bf {
        (f.global, f.unicode || f.unicode_sets)
    } else {
        let fl = get_flags_str(rt, ro)?;
        let g = fl.as_slice().contains(&(b'g' as u16));
        let u = fl.as_slice().iter().any(|&c| c == b'u' as u16 || c == b'v' as u16);
        (g, u)
    };
    if !global {
        return rt.regexp_exec_generic(this, &s);
    }
    if bf.is_some() {
        if let Some((re, f, _)) = plain_builtin_regexp(rt, ro) {
            set_last_index_slot0(rt, ro, 0);
            let input = s.as_slice();
            let n_caps = re.ngroups() + 1;
            let mut caps = [None; 16];
            let mut last_caps: Option<[Option<(usize, usize)>; 16]> = None;
            let mut elems: Option<Vec<Option<Value>>> = None;
            let mut pos = 0usize;
            loop {
                if pos > input.len() {
                    break;
                }
                let matched = if f.sticky {
                    re.match_at_into(input, pos, &mut caps[..n_caps])
                } else {
                    re.find_from_into(input, pos, &mut caps[..n_caps])
                };
                match matched {
                    Err(MatchError::StepLimit) => {
                        return Err(rt.range_error("Regular expression too complex (backtracking limit exceeded)"));
                    }
                    Ok(false) => break,
                    Ok(true) => {}
                }
                let (ms, me) = caps[0].unwrap_or((pos, pos));
                caps[0] = Some((ms, me));
                last_caps = Some(caps);
                let ms_str = slice_to_js_str(rt, &input[ms..me]);
                elems.get_or_insert_with(|| rt.heap.take_array_elems()).push(Some(Value::String(ms_str)));
                pos = if ms == me { advance_index(&s, me, unicode) } else { me };
            }
            set_last_index_slot0(rt, ro, 0);
            if let Some(lc) = last_caps {
                record_last_match(rt, &s, &lc[..n_caps]);
            }
            return match elems {
                None => Ok(Value::Null),
                Some(elems) => {
                    let len = elems.len() as u32;
                    let ap = rt.intr.array_proto;
                    let a = rt.heap.alloc_array(ap, elems, len);
                    Ok(Value::Object(a))
                }
            };
        }
    }
    rt.set_o(ro, PropKey::Atom(atoms::LAST_INDEX), Value::Number(0.0))?;
    let mut out = Vec::new();
    loop {
        let r = rt.regexp_exec_any(this, &s)?;
        let Some(ms) = matched_text(rt, &r, &s)? else { break };
        if ms.is_empty() {
            let li = rt.get_o(ro, PropKey::Atom(atoms::LAST_INDEX))?;
            let li = rt.to_length(&li)?;
            let ni = advance_index(&s, li as usize, unicode);
            rt.set_o(ro, PropKey::Atom(atoms::LAST_INDEX), Value::Number(ni as f64))?;
        }
        out.push(Value::String(ms));
    }
    if out.is_empty() {
        return Ok(Value::Null);
    }
    Ok(Value::Object(rt.new_array_from(out)))
}

fn sym_match_all(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let ro = this_obj(rt, this)?;
    let s = rt.to_js_string(&arg(args, 0))?;
    let c = rt.species_constructor(ro, rt.intr.regexp_ctor)?;
    let fl = get_flags_str(rt, ro)?;
    let matcher = rt.construct_value(&c, &[this.clone(), Value::String(fl.clone())], None)?;
    let li = rt.get_o(ro, PropKey::Atom(atoms::LAST_INDEX))?;
    let li = rt.to_length(&li)?;
    if let Value::Object(mo) = &matcher {
        rt.set_o(*mo, PropKey::Atom(atoms::LAST_INDEX), Value::Number(li))?;
    }
    let global = fl.as_slice().contains(&(b'g' as u16));
    let unicode = fl.as_slice().iter().any(|&c| c == b'u' as u16 || c == b'v' as u16);
    let p = rt.intr.regexp_string_iter_proto;
    Ok(Value::Object(rt.alloc(Object::new(Some(p), Kind::Iter(Box::new(IterState::RegExp { re: matcher, s, global, unicode, done: false }))))))
}

/// GetSubstitution (§22.1.3.19.1).
pub(crate) fn get_substitution(rt: &mut Runtime, matched: &JsStr, s: &JsStr, position: usize, captures: &[Value], named: &Value, replacement: &JsStr) -> Result<JsStr, Value> {
    let r = replacement.as_slice();
    if !r.contains(&(b'$' as u16)) {
        return Ok(replacement.clone());
    }
    let su = s.as_slice();
    let m = captures.len();
    let tail_pos = (position + matched.len()).min(su.len());
    let mut out: Vec<u16> = Vec::with_capacity(r.len());
    let mut i = 0;
    while i < r.len() {
        let c = r[i];
        if c != b'$' as u16 || i + 1 >= r.len() {
            out.push(c);
            i += 1;
            continue;
        }
        let n = r[i + 1];
        match n {
            0x24 => {
                out.push(0x24);
                i += 2;
            }
            0x26 => {
                out.extend_from_slice(matched.as_slice());
                i += 2;
            }
            0x60 => {
                out.extend_from_slice(&su[..position.min(su.len())]);
                i += 2;
            }
            0x27 => {
                out.extend_from_slice(&su[tail_pos..]);
                i += 2;
            }
            0x30..=0x39 => {
                let d1 = (n - 0x30) as usize;
                let mut idx = d1;
                let mut used = 2;
                if i + 2 < r.len() && (0x30..=0x39).contains(&r[i + 2]) {
                    let two = d1 * 10 + (r[i + 2] - 0x30) as usize;
                    if two >= 1 && two <= m {
                        idx = two;
                        used = 3;
                    }
                }
                if idx >= 1 && idx <= m {
                    if let Some(v) = captures.get(idx - 1) {
                        if !v.is_undefined() {
                            let cs = rt.to_js_string(v)?;
                            out.extend_from_slice(cs.as_slice());
                        }
                    }
                    i += used;
                } else {
                    out.push(c);
                    i += 1;
                }
            }
            0x3C => {
                if named.is_undefined() {
                    out.push(c);
                    i += 1;
                } else {
                    match r[i + 2..].iter().position(|&x| x == b'>' as u16) {
                        None => {
                            out.push(c);
                            i += 1;
                        }
                        Some(off) => {
                            let name = JsStr::from_slice(&r[i + 2..i + 2 + off]);
                            let k = rt.interner.key(&name);
                            let v = rt.get_v(named, k)?;
                            if !v.is_undefined() {
                                let cs = rt.to_js_string(&v)?;
                                out.extend_from_slice(cs.as_slice());
                            }
                            i += off + 3;
                        }
                    }
                }
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    Ok(JsStr::from_units(out))
}

fn sym_replace(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let ro = this_obj(rt, this)?;
    let s = rt.to_js_string(&arg(args, 0))?;
    let su_len = s.len();
    let replace_value = arg(args, 1);
    let functional = rt.is_callable(&replace_value);
    let replace_str = if functional { JsStr::empty() } else { rt.to_js_string(&replace_value)? };
    let bf = builtin_flags(rt, ro);
    let (global, unicode) = if let Some(f) = bf {
        (f.global, f.unicode || f.unicode_sets)
    } else {
        let fl = get_flags_str(rt, ro)?;
        let g = fl.as_slice().contains(&(b'g' as u16));
        let u = fl.as_slice().iter().any(|&c| c == b'u' as u16 || c == b'v' as u16);
        (g, u)
    };
    if bf.is_some() {
        if let Some((re, f, li)) = plain_builtin_regexp(rt, ro) {
            if re.group_names().is_empty() {
                let n_caps = re.ngroups() + 1;
                let su = s.as_slice();
                if !functional {
                    let r = replace_str.as_slice();
                    let has_dollar = r.contains(&(b'$' as u16));
                    let is_dollar1 = r == [b'$' as u16, b'1' as u16] && n_caps >= 2;
                    let mut caps = [None; 16];
                    let mut last_caps: Option<[Option<(usize, usize)>; 16]> = None;
                    let mut out = OutUnits::new();
                    let mut next_pos = 0usize;
                    let mut pos = if global { 0 } else if f.sticky { li } else { 0 };
                    let mut last_me = 0usize;
                    loop {
                        if pos > su.len() {
                            break;
                        }
                        let matched = if f.sticky {
                            re.match_at_into(su, pos, &mut caps[..n_caps])
                        } else {
                            re.find_from_into(su, pos, &mut caps[..n_caps])
                        };
                        match matched {
                            Err(MatchError::StepLimit) => {
                                return Err(rt.range_error("Regular expression too complex (backtracking limit exceeded)"));
                            }
                            Ok(false) => break,
                            Ok(true) => {}
                        }
                        let (ms, me) = caps[0].unwrap_or((pos, pos));
                        caps[0] = Some((ms, me));
                        last_caps = Some(caps);
                        last_me = me;
                        if ms >= next_pos {
                            out.extend_from_slice(&su[next_pos..ms]);
                            if !has_dollar {
                                out.extend_from_slice(r);
                            } else if is_dollar1 {
                                if let Some((a, b)) = caps[1] {
                                    out.extend_from_slice(&su[a..b]);
                                }
                            } else {
                                append_substitution_caps(&mut out, su, ms, me, &caps[..n_caps], r);
                            }
                            next_pos = me;
                        }
                        if !global {
                            break;
                        }
                        pos = if ms == me { advance_index(&s, me, unicode) } else { me };
                    }
                    if global {
                        set_last_index_slot0(rt, ro, 0);
                    } else if f.sticky {
                        set_last_index_slot0(rt, ro, if last_caps.is_some() { last_me } else { 0 });
                    }
                    return if let Some(lc) = last_caps {
                        record_last_match(rt, &s, &lc[..n_caps]);
                        if next_pos < su.len() {
                            out.extend_from_slice(&su[next_pos..]);
                        }
                        Ok(Value::String(out.into_js_str()))
                    } else {
                        Ok(Value::String(s))
                    };
                } else if n_caps == 1 {
                    let mut caps = [None; 1];
                    let mut spans_stack = [(0usize, 0usize); 16];
                    let mut spans_len = 0usize;
                    let mut spans_heap: Vec<(usize, usize)> = Vec::new();
                    let mut pos = if global { 0 } else if f.sticky { li } else { 0 };
                    let mut last_span: Option<(usize, usize)> = None;
                    loop {
                        if pos > su.len() {
                            break;
                        }
                        let matched = if f.sticky {
                            re.match_at_into(su, pos, &mut caps)
                        } else {
                            re.find_from_into(su, pos, &mut caps)
                        };
                        match matched {
                            Err(MatchError::StepLimit) => {
                                return Err(rt.range_error("Regular expression too complex (backtracking limit exceeded)"));
                            }
                            Ok(false) => break,
                            Ok(true) => {}
                        }
                        let (ms, me) = caps[0].unwrap_or((pos, pos));
                        last_span = Some((ms, me));
                        if spans_heap.is_empty() && spans_len < spans_stack.len() {
                            spans_stack[spans_len] = (ms, me);
                            spans_len += 1;
                        } else {
                            if spans_heap.is_empty() {
                                spans_heap.reserve(32);
                                spans_heap.extend_from_slice(&spans_stack[..spans_len]);
                            }
                            spans_heap.push((ms, me));
                        }
                        if !global {
                            break;
                        }
                        pos = if ms == me { advance_index(&s, me, unicode) } else { me };
                    }
                    if global {
                        set_last_index_slot0(rt, ro, 0);
                    } else if f.sticky {
                        set_last_index_slot0(rt, ro, last_span.map_or(0, |(_, me)| me));
                    }
                    let Some(ls) = last_span else {
                        return Ok(Value::String(s));
                    };
                    record_last_match(rt, &s, &[Some(ls)]);
                    let spans: &[(usize, usize)] = if spans_heap.is_empty() {
                        &spans_stack[..spans_len]
                    } else {
                        &spans_heap
                    };
                    let mut out = OutUnits::new();
                    let mut next_pos = 0usize;
                    for &(a, b) in spans {
                        let matched_str = slice_to_js_str(rt, &su[a..b]);
                        let call_args = [
                            Value::String(matched_str),
                            Value::Number(a as f64),
                            Value::String(s.clone()),
                        ];
                        let rep_v = rt.call_value(&replace_value, &Value::Undefined, &call_args)?;
                        let rep = rt.to_js_string(&rep_v)?;
                        if a >= next_pos {
                            out.extend_from_slice(&su[next_pos..a]);
                            out.extend_from_slice(rep.as_slice());
                            next_pos = b;
                        }
                    }
                    if next_pos < su.len() {
                        out.extend_from_slice(&su[next_pos..]);
                    }
                    return Ok(Value::String(out.into_js_str()));
                }
            }
        }
    }
    if global {
        rt.set_o(ro, PropKey::Atom(atoms::LAST_INDEX), Value::Number(0.0))?;
    }
    // Matches of the built-in exec stay positions unless they have named
    // groups (whose object the replacer sees): the result arrays would only
    // be read back here.
    let mut results = Vec::new();
    loop {
        let r = match rt.regexp_exec_any(this, &s)? {
            Exec::Builtin(ro, re, caps) if !re.group_names().is_empty() => Exec::Object(Value::Object(rt.match_object(&re, &s, &caps, ro))),
            Exec::Object(v) if !v.is_object() => break,
            Exec::Fail => break,
            r => r,
        };
        if !global {
            results.push(r);
            break;
        }
        let ms = matched_text(rt, &r, &s)?;
        results.push(r);
        if ms.is_some_and(|m| m.is_empty()) {
            let li = rt.get_o(ro, PropKey::Atom(atoms::LAST_INDEX))?;
            let li = rt.to_length(&li)?;
            let ni = advance_index(&s, li as usize, unicode);
            rt.set_o(ro, PropKey::Atom(atoms::LAST_INDEX), Value::Number(ni as f64))?;
        }
    }
    if results.is_empty() {
        return Ok(Value::String(s));
    }
    let su = s.as_slice();
    let mut out: Vec<u16> = Vec::with_capacity(su.len());
    let mut next_pos = 0usize;
    for r in results {
        let (matched, pos, caps, named) = match r {
            Exec::Builtin(_, _, caps) => {
                let (a, b) = caps[0].unwrap_or((0, 0));
                let groups: Vec<Value> = if caps.len() <= 1 {
                    Vec::new()
                } else {
                    caps[1..]
                        .iter()
                        .map(|c| c.map_or(Value::Undefined, |(x, y)| Value::String(slice_to_js_str(rt, &su[x..y]))))
                        .collect()
                };
                (slice_to_js_str(rt, &su[a..b]), a, groups, Value::Undefined)
            }
            Exec::Object(Value::Object(mo)) => {
                let ncaps = (rt.length_of(mo)? - 1.0).max(0.0) as usize;
                let m0 = rt.get_o(mo, PropKey::Index(0))?;
                let matched = rt.to_js_string(&m0)?;
                let pos = rt.get_o(mo, PropKey::Atom(atoms::INDEX))?;
                let pos = rt.to_integer_or_inf(&pos)?.clamp(0.0, su_len as f64) as usize;
                let mut caps = Vec::with_capacity(ncaps);
                for n in 1..=ncaps {
                    let c = rt.get_o(mo, PropKey::Index(n as u32))?;
                    caps.push(if c.is_undefined() { c } else { Value::String(rt.to_js_string(&c)?) });
                }
                let named = rt.get_o(mo, PropKey::Atom(atoms::GROUPS))?;
                (matched, pos, caps, named)
            }
            _ => continue,
        };
        let replacement = if functional {
            let r = if caps.len() <= 4 {
                let mut buf = [
                    Value::Undefined,
                    Value::Undefined,
                    Value::Undefined,
                    Value::Undefined,
                    Value::Undefined,
                    Value::Undefined,
                    Value::Undefined,
                    Value::Undefined,
                ];
                let mut k = 0;
                buf[k] = Value::String(matched.clone());
                k += 1;
                for c in &caps {
                    buf[k] = c.clone();
                    k += 1;
                }
                buf[k] = Value::Number(pos as f64);
                k += 1;
                buf[k] = Value::String(s.clone());
                k += 1;
                if !named.is_undefined() {
                    buf[k] = named.clone();
                    k += 1;
                }
                rt.call_value(&replace_value, &Value::Undefined, &buf[..k])?
            } else {
                let mut cargs = Vec::with_capacity(caps.len() + 4);
                cargs.push(Value::String(matched.clone()));
                cargs.extend(caps.iter().cloned());
                cargs.push(Value::Number(pos as f64));
                cargs.push(Value::String(s.clone()));
                if !named.is_undefined() {
                    cargs.push(named.clone());
                }
                rt.call_value(&replace_value, &Value::Undefined, &cargs)?
            };
            rt.to_js_string(&r)?
        } else {
            let named = if named.is_undefined() { named } else { Value::Object(rt.to_object(&named)?) };
            get_substitution(rt, &matched, &s, pos, &caps, &named, &replace_str)?
        };
        if pos >= next_pos {
            out.extend_from_slice(&su[next_pos..pos]);
            out.extend_from_slice(replacement.as_slice());
            next_pos = pos + matched.len();
        }
    }
    if next_pos < su.len() {
        out.extend_from_slice(&su[next_pos..]);
    }
    Ok(Value::String(JsStr::from_units(out)))
}

fn sym_search(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let ro = this_obj(rt, this)?;
    let s = rt.to_js_string(&arg(args, 0))?;
    let prev = rt.get_o(ro, PropKey::Atom(atoms::LAST_INDEX))?;
    if !Runtime::same_value(&prev, &Value::Number(0.0)) {
        rt.set_o(ro, PropKey::Atom(atoms::LAST_INDEX), Value::Number(0.0))?;
    }
    let r = rt.regexp_exec_generic(this, &s)?;
    let cur = rt.get_o(ro, PropKey::Atom(atoms::LAST_INDEX))?;
    if !Runtime::same_value(&cur, &prev) {
        rt.set_o(ro, PropKey::Atom(atoms::LAST_INDEX), prev)?;
    }
    match r {
        Value::Object(mo) => rt.get_o(mo, PropKey::Atom(atoms::INDEX)),
        _ => Ok(Value::Number(-1.0)),
    }
}

fn sym_split(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let ro = this_obj(rt, this)?;
    let s = rt.to_js_string(&arg(args, 0))?;
    let c = rt.species_constructor(ro, rt.intr.regexp_ctor)?;
    let fl = get_flags_str(rt, ro)?;
    let unicode = fl.as_slice().iter().any(|&c| c == b'u' as u16 || c == b'v' as u16);
    let new_flags = if fl.as_slice().contains(&(b'y' as u16)) { fl } else { JsStr::concat(&fl, &JsStr::new("y")) };
    let splitter = rt.construct_value(&c, &[this.clone(), Value::String(new_flags)], None)?;
    let so = this_obj(rt, &splitter)?;
    let lim = arg(args, 1);
    let lim = if lim.is_undefined() { u32::MAX } else { rt.to_uint32(&lim)? };
    let mut out: Vec<Value> = Vec::new();
    if lim == 0 {
        return Ok(Value::Object(rt.new_array_from(out)));
    }
    let su = s.as_slice();
    let size = su.len();
    if size == 0 {
        let z = rt.regexp_exec_generic(&splitter, &s)?;
        if !z.is_null() {
            return Ok(Value::Object(rt.new_array_from(out)));
        }
        out.push(Value::String(s.clone()));
        return Ok(Value::Object(rt.new_array_from(out)));
    }
    let mut p = 0usize;
    let mut q = 0usize;
    while q < size {
        rt.set_o(so, PropKey::Atom(atoms::LAST_INDEX), Value::Number(q as f64))?;
        let z = rt.regexp_exec_generic(&splitter, &s)?;
        let zo = match z {
            Value::Object(o) => o,
            _ => {
                q = advance_index(&s, q, unicode);
                continue;
            }
        };
        let e = rt.get_o(so, PropKey::Atom(atoms::LAST_INDEX))?;
        let e = (rt.to_length(&e)? as usize).min(size);
        if e == p {
            q = advance_index(&s, q, unicode);
            continue;
        }
        out.push(Value::String(JsStr::from_slice(&su[p..q.min(size)])));
        if out.len() as u32 == lim {
            return Ok(Value::Object(rt.new_array_from(out)));
        }
        p = e;
        let ncaps = (rt.length_of(zo)? - 1.0).max(0.0) as u32;
        for i in 1..=ncaps {
            out.push(rt.get_o(zo, PropKey::Index(i))?);
            if out.len() as u32 == lim {
                return Ok(Value::Object(rt.new_array_from(out)));
            }
        }
        q = p;
    }
    out.push(Value::String(JsStr::from_slice(&su[p.min(size)..])));
    Ok(Value::Object(rt.new_array_from(out)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags_of(rt: &mut Runtime, src: &str) -> Option<String> {
        let v = rt.eval(src, "t.js").unwrap_or_else(|e| panic!("{src}: {}", e.message));
        let o = v.as_object().unwrap();
        builtin_flags(rt, o).map(|f| flags_string(&f).to_rust_string())
    }

    /// Plain RegExps answer their flags without the getters; one whose
    /// getters a script could have changed does not.
    #[test]
    fn builtin_flags_only_for_untouched_regexps() {
        let mut rt = Runtime::new();
        assert_eq!(flags_of(&mut rt, "new RegExp('a', 'yvgd')").as_deref(), Some("dgvy"));
        assert_eq!(flags_of(&mut rt, "var r = /a/i; r.lastIndex = 3; r").as_deref(), Some("i"));
        assert_eq!(flags_of(&mut rt, "Object.defineProperty(/a/, 'global', { value: true })"), None);
        assert_eq!(flags_of(&mut rt, "class R extends RegExp {} new R('a')"), None);
        assert_eq!(flags_of(&mut rt, "Object.defineProperty(RegExp.prototype, 'dotAll', { get() { return true; } }); /a/"), None);
    }
}

/// Group `n` of the last match (0: all of it), or the empty string.
fn legacy_group(rt: &mut Runtime, n: usize) -> R {
    Ok(match &rt.last_match {
        Some((input, groups, _)) => match groups[n] {
            Some((a, b)) => Value::String(input.substring(a, b)),
            None => Value::str(""),
        },
        None => Value::str(""),
    })
}
fn legacy_0(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    legacy_group(rt, 0)
}
fn legacy_1(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    legacy_group(rt, 1)
}
fn legacy_2(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    legacy_group(rt, 2)
}
fn legacy_3(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    legacy_group(rt, 3)
}
fn legacy_4(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    legacy_group(rt, 4)
}
fn legacy_5(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    legacy_group(rt, 5)
}
fn legacy_6(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    legacy_group(rt, 6)
}
fn legacy_7(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    legacy_group(rt, 7)
}
fn legacy_8(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    legacy_group(rt, 8)
}
fn legacy_9(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    legacy_group(rt, 9)
}
fn legacy_last_paren(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    match rt.last_match.as_ref().map(|m| m.2) {
        Some(n) if n > 1 && n <= 10 => legacy_group(rt, n - 1),
        _ => Ok(Value::str("")),
    }
}
fn legacy_left(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    Ok(match &rt.last_match {
        Some((input, groups, _)) => Value::String(input.substring(0, groups[0].map_or(0, |g| g.0))),
        None => Value::str(""),
    })
}
fn legacy_right(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    Ok(match &rt.last_match {
        Some((input, groups, _)) => Value::String(input.substring(groups[0].map_or(0, |g| g.1), input.as_slice().len())),
        None => Value::str(""),
    })
}
fn legacy_input(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    Ok(match &rt.last_match {
        Some((input, ..)) => Value::String(input.clone()),
        None => Value::str(""),
    })
}
