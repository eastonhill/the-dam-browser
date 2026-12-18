//! ECMAScript regular expressions (ECMA-262 §22.2 + Annex B.1.2).
//!
//! Pipeline: UTF-16 pattern -> AST (`Parser`) -> small instruction set (`Compiler`)
//! -> backtracking VM with an explicit stack (`Regex::run`). No recursion on input
//! length; pattern nesting is capped at `MAX_DEPTH`.

/// Maximum group/lookaround nesting depth in a pattern.
const MAX_DEPTH: usize = 250;
/// Maximum number of capture groups.
const MAX_GROUPS: usize = 32767;
/// Base budget of backtrack steps + loop iterations per call.
const STEP_LIMIT: u64 = 20_000_000;
/// Maximum backtrack-stack entries (16 bytes each).
const MAX_STACK: usize = 10_000_000;
/// Unbounded quantifier maximum.
const INF: u32 = u32::MAX;
/// "No register" / "unset capture slot".
const NONE: u32 = u32::MAX;

#[derive(Clone, Copy, Default, Debug)]
pub struct Flags {
    pub global: bool,
    pub ignore_case: bool,
    pub multiline: bool,
    pub dot_all: bool,
    pub unicode: bool,
    pub sticky: bool,
    pub has_indices: bool,
    /// `v`: unicode mode with set notation in classes.
    pub unicode_sets: bool,
}

impl Flags {
    /// Parses a flags string; `None` on an unknown or duplicated flag.
    pub fn parse(s: &[u16]) -> Option<Flags> {
        let mut f = Flags::default();
        for &u in s {
            let slot = match char::from_u32(u as u32)? {
                'd' => &mut f.has_indices,
                'g' => &mut f.global,
                'i' => &mut f.ignore_case,
                'm' => &mut f.multiline,
                's' => &mut f.dot_all,
                'u' => &mut f.unicode,
                'v' => &mut f.unicode_sets,
                'y' => &mut f.sticky,
                _ => return None,
            };
            if *slot {
                return None;
            }
            *slot = true;
        }
        if f.unicode && f.unicode_sets {
            return None;
        }
        Some(f)
    }
}

/// Matching gave up (catastrophic backtracking guard).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchError {
    StepLimit,
}

/// Capture slots: index 0 is the whole match.
pub type Captures = Vec<Option<(usize, usize)>>;

// ---------------------------------------------------------------- characters

fn is_lead(c: u32) -> bool {
    (0xD800..0xDC00).contains(&c)
}
fn is_trail(c: u32) -> bool {
    (0xDC00..0xE000).contains(&c)
}
fn combine(l: u32, t: u32) -> u32 {
    0x10000 + ((l - 0xD800) << 10) + (t - 0xDC00)
}
fn is_line_term(c: u32) -> bool {
    matches!(c, 0x0A | 0x0D | 0x2028 | 0x2029)
}
fn ch(c: u32) -> char {
    char::from_u32(c).unwrap_or('\u{FFFD}')
}
fn hex_val(c: u32) -> Option<u32> {
    char::from_u32(c)?.to_digit(16)
}
fn dec_val(c: u32) -> Option<u32> {
    char::from_u32(c)?.to_digit(10)
}

/// Single-char uppercase mapping (identity if it expands or `c` is a surrogate).
fn upper1(c: u32) -> u32 {
    let Some(x) = char::from_u32(c) else { return c };
    let mut it = x.to_uppercase();
    match (it.next(), it.next()) {
        (Some(u), None) => u as u32,
        _ => c,
    }
}
fn lower1(c: u32) -> u32 {
    let Some(x) = char::from_u32(c) else { return c };
    let mut it = x.to_lowercase();
    match (it.next(), it.next()) {
        (Some(u), None) => u as u32,
        _ => c,
    }
}

/// Canonicalize (§22.2.2.7.3). Unicode mode approximates simple case folding.
fn canon(c: u32, unicode: bool) -> u32 {
    if c < 128 {
        let b = c as u8;
        return if unicode { b.to_ascii_lowercase() } else { b.to_ascii_uppercase() } as u32;
    }
    if unicode {
        match c {
            // U+0131 has no simple fold (only the Turkic one).
            0x0131 => c,
            // Simple case folding mappings (CaseFolding.txt status S).
            0x1FD3 => 0x0390,
            0x1FE3 => 0x03B0,
            0xFB05 => 0xFB06,
            _ => lower1(upper1(c)),
        }
    } else {
        let u = upper1(c);
        if u < 128 { c } else { u }
    }
}

/// (lowercase key, extra member) pairs of case-equivalence classes that the
/// lower/upper mappings of the key alone do not reach.
const FOLD_EXTRA: &[(u32, u32)] = &[
    (0x6B, 0x212A),
    (0x73, 0x17F),
    (0xE5, 0x212B),
    (0x3C9, 0x2126),
    (0x3C3, 0x3C2),
    (0x3BC, 0xB5),
    (0x3B2, 0x3D0),
    (0x3B8, 0x3D1),
    (0x3B8, 0x3F4),
    (0x3C6, 0x3D5),
    (0x3C0, 0x3D6),
    (0x3BA, 0x3F0),
    (0x3C1, 0x3F1),
    (0x3B5, 0x3F5),
    (0x1E61, 0x1E9B),
    (0x3B9, 0x345),
    (0x3B9, 0x1FBE),
    (0x1C6, 0x1C5),
    (0x1C9, 0x1C8),
    (0x1CC, 0x1CB),
    (0x1F3, 0x1F2),
    (0xDF, 0x1E9E),
    (0x0390, 0x1FD3),
    (0x03B0, 0x1FE3),
    (0xFB06, 0xFB05),
];

/// Other characters with the same Canonicalize value as `c`; returns the count.
fn equivs(c: u32, unicode: bool, out: &mut [u32; 12]) -> usize {
    let mut n = 0;
    if c < 128 {
        let b = c as u8;
        if b.is_ascii_alphabetic() {
            out[0] = (b ^ 0x20) as u32;
            n = 1;
            if unicode {
                match b | 0x20 {
                    b'k' => {
                        out[1] = 0x212A;
                        n = 2;
                    }
                    b's' => {
                        out[1] = 0x17F;
                        n = 2;
                    }
                    _ => {}
                }
            }
        }
        return n;
    }
    let k = canon(c, unicode);
    let lk = lower1(k);
    let mut add = |x: u32, n: &mut usize| {
        if x != c && *n < out.len() && !out[..*n].contains(&x) && canon(x, unicode) == k {
            out[*n] = x;
            *n += 1;
        }
    };
    for x in [k, lk, upper1(k), lower1(c), upper1(c)] {
        add(x, &mut n);
    }
    for &(key, x) in FOLD_EXTRA {
        if key == lk || key == k {
            add(x, &mut n);
            add(key, &mut n);
        }
    }
    n
}

mod props;
mod unicode_tables;
use props::Prop;

/// A set of code points: sorted disjoint ranges plus (property, negated)
/// tests, and for `v`-mode classes nested sets combined by union (`subs`),
/// intersection (`inter`) and difference (`minus`), optionally complemented.
#[derive(Clone, Debug, Default)]
struct CharSet {
    ranges: Vec<(u32, u32)>,
    props: Vec<(Prop, bool)>,
    subs: Vec<CharSet>,
    inter: Vec<CharSet>,
    minus: Vec<CharSet>,
    negated: bool,
}

impl CharSet {
    fn of(r: &[(u32, u32)]) -> CharSet {
        CharSet { ranges: r.to_vec(), ..CharSet::default() }
    }
    fn simple(&self) -> bool {
        self.subs.is_empty() && self.inter.is_empty() && self.minus.is_empty() && !self.negated
    }
    fn add_set(&mut self, o: CharSet) {
        if o.simple() {
            self.ranges.extend(o.ranges);
            self.props.extend(o.props);
            self.subs.extend(o.subs);
        } else {
            self.subs.push(o);
        }
    }
    fn normalize(&mut self) {
        self.ranges.sort_unstable();
        let mut out: Vec<(u32, u32)> = Vec::with_capacity(self.ranges.len());
        for &(lo, hi) in &self.ranges {
            match out.last_mut() {
                Some(last) if lo <= last.1.saturating_add(1) => last.1 = last.1.max(hi),
                _ => out.push((lo, hi)),
            }
        }
        self.ranges = out;
    }
    /// Complement of a range-only set over all code points.
    fn complement(mut self) -> CharSet {
        self.normalize();
        let mut out = Vec::new();
        let mut next = 0u32;
        for &(lo, hi) in &self.ranges {
            if lo > next {
                out.push((next, lo - 1));
            }
            next = hi.saturating_add(1);
        }
        if next <= 0x10FFFF {
            out.push((next, 0x10FFFF));
        }
        CharSet { ranges: out, ..CharSet::default() }
    }
    fn has(&self, c: u32) -> bool {
        let base = self.has_base(c) || self.subs.iter().any(|s| s.has(c));
        (base && self.inter.iter().all(|s| s.has(c)) && !self.minus.iter().any(|s| s.has(c))) != self.negated
    }
    fn has_base(&self, c: u32) -> bool {
        use std::cmp::Ordering::*;
        self.ranges
            .binary_search_by(|&(lo, hi)| {
                if c < lo {
                    Greater
                } else if c > hi {
                    Less
                } else {
                    Equal
                }
            })
            .is_ok()
            || self.props.iter().any(|&(p, neg)| p.has(c) != neg)
    }
}

/// WhiteSpace + LineTerminator (§22.2.2.9 CharacterClassEscape :: s).
const SPACE: &[(u32, u32)] = &[
    (0x09, 0x0D),
    (0x20, 0x20),
    (0xA0, 0xA0),
    (0x1680, 0x1680),
    (0x2000, 0x200A),
    (0x2028, 0x2029),
    (0x202F, 0x202F),
    (0x205F, 0x205F),
    (0x3000, 0x3000),
    (0xFEFF, 0xFEFF),
];
const DIGIT: &[(u32, u32)] = &[(0x30, 0x39)];
const WORD: &[(u32, u32)] = &[(0x30, 0x39), (0x41, 0x5A), (0x5F, 0x5F), (0x61, 0x7A)];
/// WordCharacters under /iu (§22.2.2.9.2): adds U+017F and U+212A.
const WORD_IU: &[(u32, u32)] =
    &[(0x30, 0x39), (0x41, 0x5A), (0x5F, 0x5F), (0x61, 0x7A), (0x17F, 0x17F), (0x212A, 0x212A)];

// ----------------------------------------------------------------------- AST

#[derive(Debug)]
enum Node {
    Empty,
    Char(u32),
    Any,
    /// (set index, inverted)
    Class(usize, bool),
    Seq(Vec<Node>),
    Alt(Vec<Node>),
    /// Capturing group with its index.
    Group(Box<Node>, usize),
    /// Captures `cap_lo..cap_hi` (group indices) are reset on each iteration.
    Repeat { node: Box<Node>, min: u32, max: u32, greedy: bool, cap_lo: usize, cap_hi: usize },
    Look { node: Box<Node>, behind: bool, neg: bool },
    BackRef(usize),
    /// `\k<name>` for a duplicated name: the first group that is set.
    BackRefAny(Vec<usize>),
    LineStart,
    LineEnd,
    WordB(bool),
    /// `(?ims-ims:...)`: flags switched on (true) or off (false) inside.
    Mods { node: Box<Node>, icase: Option<bool>, multiline: Option<bool>, dot_all: Option<bool> },
}

/// An operand of a `v`-mode class: a single character (may start a range)
/// or a set with its strings and string-property alternatives.
enum VOperand {
    Char(u32),
    Set(CharSet, Vec<Vec<u32>>, Vec<Node>),
}

/// Result of a class atom / character escape.
enum Item {
    Char(u32),
    Set(CharSet),
}

// -------------------------------------------------------------------- parser

struct Parser {
    s: Vec<u32>,
    i: usize,
    u: bool,
    /// `v` flag: class set notation.
    v: bool,
    icase: bool,
    /// Pattern contains a GroupName (enables `\k<name>` in non-unicode mode).
    named: bool,
    /// Total capture groups (pre-scanned).
    total: usize,
    /// Pre-scanned (name, index) for forward `\k` references.
    pre: Vec<(Vec<u16>, usize)>,
    names: Vec<(Vec<u16>, usize)>,
    /// For each entry of `names`: the (disjunction, alternative) path to it.
    name_paths: Vec<Vec<(u32, u32)>>,
    /// The (disjunction, alternative) path to the cursor.
    path: Vec<(u32, u32)>,
    ndisj: u32,
    ngroups: usize,
    sets: Vec<CharSet>,
}

/// Two groups can both participate in a match unless some disjunction puts
/// them in different alternatives.
fn may_coexist(a: &[(u32, u32)], b: &[(u32, u32)]) -> bool {
    for (x, y) in a.iter().zip(b) {
        if x != y {
            return x.0 != y.0;
        }
    }
    true
}

type PResult<T> = Result<T, String>;

fn err<T>(m: &str) -> PResult<T> {
    Err(m.to_string())
}

impl Parser {
    fn peek(&self) -> Option<u32> {
        self.s.get(self.i).copied()
    }
    fn peek_at(&self, k: usize) -> Option<u32> {
        self.s.get(self.i.checked_add(k)?).copied()
    }
    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c as u32) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn bump(&mut self) -> Option<u32> {
        let c = self.peek()?;
        self.i += 1;
        Some(c)
    }

    /// Counts capture groups and collects group names ahead of the real parse.
    fn prescan(&mut self) {
        let (mut i, mut n, mut in_class) = (0usize, 0usize, false);
        while i < self.s.len() {
            match ch(self.s[i]) {
                '\\' => i += 1,
                '[' => in_class = true,
                ']' => in_class = false,
                '(' if !in_class => {
                    let at = |k: usize| self.s.get(i + k).map(|&c| ch(c));
                    if at(1) != Some('?') {
                        n += 1;
                    } else if at(2) == Some('<') && !matches!(at(3), Some('=') | Some('!')) {
                        n += 1;
                        self.named = true;
                        let save = self.i;
                        self.i = i + 3;
                        if let Ok(name) = self.group_name() {
                            self.pre.push((name, n));
                        }
                        self.i = save;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        self.total = n;
    }

    fn hex_n(&mut self, n: usize) -> Option<u32> {
        let save = self.i;
        let mut v = 0u32;
        for _ in 0..n {
            match self.peek().and_then(hex_val) {
                Some(d) => {
                    v = v * 16 + d;
                    self.i += 1;
                }
                None => {
                    self.i = save;
                    return None;
                }
            }
        }
        Some(v)
    }

    /// After `\u`: `XXXX`, and with `uni` also `{X...}` and surrogate-pair escapes.
    fn u_escape(&mut self, uni: bool) -> Option<u32> {
        let save = self.i;
        if uni && self.eat('{') {
            let (mut v, mut n) = (0u32, 0usize);
            while let Some(d) = self.peek().and_then(hex_val) {
                v = v * 16 + d;
                if v > 0x10FFFF {
                    self.i = save;
                    return None;
                }
                self.i += 1;
                n += 1;
            }
            if n == 0 || !self.eat('}') {
                self.i = save;
                return None;
            }
            return Some(v);
        }
        let v = self.hex_n(4)?;
        if uni && is_lead(v) {
            let s2 = self.i;
            if self.eat('\\') && self.eat('u')
                && let Some(t) = self.hex_n(4)
                    && is_trail(t) {
                        return Some(combine(v, t));
                    }
            self.i = s2;
        }
        Some(v)
    }

    /// GroupName body after `<`, consuming the closing `>`.
    fn group_name(&mut self) -> PResult<Vec<u16>> {
        const BAD: &str = "Invalid capture group name";
        let mut out: Vec<u16> = Vec::new();
        loop {
            let Some(mut c) = self.bump() else { return err(BAD) };
            if c == '>' as u32 {
                break;
            }
            if c == '\\' as u32 {
                if !self.eat('u') {
                    return err(BAD);
                }
                let Some(v) = self.u_escape(true) else { return err(BAD) };
                c = v;
            } else if is_lead(c)
                && let Some(t) = self.peek().filter(|&t| is_trail(t)) {
                    c = combine(c, t);
                    self.i += 1;
                }
            let Some(x) = char::from_u32(c) else { return err(BAD) };
            let ok = x == '$'
                || x == '_'
                || if out.is_empty() {
                    x.is_alphabetic()
                } else {
                    x.is_alphanumeric() || c == 0x200C || c == 0x200D
                };
            if !ok {
                return err(BAD);
            }
            let mut buf = [0u16; 2];
            out.extend_from_slice(x.encode_utf16(&mut buf));
        }
        if out.is_empty() {
            return err(BAD);
        }
        Ok(out)
    }

    /// Disjunction :: Alternative ( `|` Alternative )*
    fn disjunction(&mut self, depth: usize) -> PResult<Node> {
        if depth > MAX_DEPTH {
            return err("Regular expression too large");
        }
        let mut alts = Vec::new();
        let id = self.ndisj;
        self.ndisj += 1;
        loop {
            self.path.push((id, alts.len() as u32));
            let a = self.alternative(depth);
            self.path.pop();
            alts.push(a?);
            if !self.eat('|') {
                break;
            }
        }
        Ok(if alts.len() == 1 { alts.swap_remove(0) } else { Node::Alt(alts) })
    }

    fn alternative(&mut self, depth: usize) -> PResult<Node> {
        let mut items = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' as u32 || c == ')' as u32 {
                break;
            }
            items.push(self.term(depth)?);
        }
        Ok(match items.len() {
            0 => Node::Empty,
            1 => items.swap_remove(0),
            _ => Node::Seq(items),
        })
    }

    /// Term :: Assertion | Atom Quantifier?
    fn term(&mut self, depth: usize) -> PResult<Node> {
        let Some(c) = self.peek() else { return Ok(Node::Empty) };
        let cap_lo = self.ngroups + 1;
        let (node, quantifiable) = match ch(c) {
            '^' => {
                self.i += 1;
                (Node::LineStart, false)
            }
            '$' => {
                self.i += 1;
                (Node::LineEnd, false)
            }
            '(' => self.group(depth)?,
            '.' => {
                self.i += 1;
                (Node::Any, true)
            }
            '[' if self.v => {
                self.i += 1;
                (self.class_v_node()?, true)
            }
            '[' => (self.class()?, true),
            '\\' => self.atom_escape()?,
            '*' | '+' | '?' => return err("Nothing to repeat"),
            '{' => {
                if self.u {
                    return err("Nothing to repeat");
                }
                let save = self.i;
                if self.braces()?.is_some() {
                    return err("Nothing to repeat");
                }
                self.i = save + 1;
                (Node::Char(c), true)
            }
            '}' | ']' if self.u => return err("Lone quantifier brackets"),
            _ => {
                self.i += 1;
                (Node::Char(c), true)
            }
        };
        let Some((min, max)) = self.quantifier()? else { return Ok(node) };
        if !quantifiable {
            return err("Nothing to repeat");
        }
        let greedy = !self.eat('?');
        Ok(Node::Repeat { node: Box::new(node), min, max, greedy, cap_lo, cap_hi: self.ngroups + 1 })
    }

    fn quantifier(&mut self) -> PResult<Option<(u32, u32)>> {
        let q = match self.peek().map(ch) {
            Some('*') => (0, INF),
            Some('+') => (1, INF),
            Some('?') => (0, 1),
            Some('{') => {
                return match self.braces()? {
                    Some(q) => Ok(Some(q)),
                    None if self.u => err("Incomplete quantifier"),
                    None => Ok(None),
                };
            }
            _ => return Ok(None),
        };
        self.i += 1;
        Ok(Some(q))
    }

    fn digits(&mut self) -> Option<u64> {
        let mut v: Option<u64> = None;
        while let Some(d) = self.peek().and_then(dec_val) {
            v = Some(v.unwrap_or(0).saturating_mul(10).saturating_add(d as u64));
            self.i += 1;
        }
        v
    }

    /// `{n}`, `{n,}`, `{n,m}` at the cursor; `None` (cursor restored) if malformed.
    fn braces(&mut self) -> PResult<Option<(u32, u32)>> {
        let save = self.i;
        let clamp = |v: u64| v.min((INF - 1) as u64) as u32;
        if !self.eat('{') {
            return Ok(None);
        }
        let Some(n) = self.digits() else {
            self.i = save;
            return Ok(None);
        };
        if self.eat('}') {
            return Ok(Some((clamp(n), clamp(n))));
        }
        if self.eat(',') {
            if self.eat('}') {
                return Ok(Some((clamp(n), INF)));
            }
            if let Some(m) = self.digits()
                && self.eat('}') {
                    if n > m {
                        return err("numbers out of order in {} quantifier");
                    }
                    return Ok(Some((clamp(n), clamp(m))));
                }
        }
        self.i = save;
        Ok(None)
    }

    /// Any `( ... )` form. Returns (node, quantifiable).
    fn group(&mut self, depth: usize) -> PResult<(Node, bool)> {
        self.i += 1;
        // 0: non-capturing, 1: capturing, 2: lookaround
        let (mut kind, mut behind, mut neg) = (1u8, false, false);
        let mut name = None;
        if self.eat('?') {
            match self.bump().map(ch) {
                Some(':') => kind = 0,
                Some('i' | 'm' | 's' | '-') => {
                    self.i -= 1;
                    return self.modifiers(depth);
                }
                Some('=') => kind = 2,
                Some('!') => (kind, neg) = (2, true),
                Some('<') => {
                    if self.eat('=') {
                        (kind, behind) = (2, true);
                    } else if self.eat('!') {
                        (kind, behind, neg) = (2, true, true);
                    } else {
                        let n = self.group_name()?;
                        // ES2025: a name may repeat in different alternatives.
                        let clash = self.names.iter().zip(&self.name_paths).any(|((x, _), p)| *x == n && may_coexist(p, &self.path));
                        if clash {
                            return err("Duplicate capture group name");
                        }
                        name = Some(n);
                    }
                }
                _ => return err("Invalid group"),
            }
        }
        let mut index = 0;
        if kind == 1 {
            self.ngroups += 1;
            index = self.ngroups;
            if index > MAX_GROUPS {
                return err("Too many captures");
            }
            if let Some(n) = name {
                self.names.push((n, index));
                self.name_paths.push(self.path.clone());
            }
        }
        let body = self.disjunction(depth + 1)?;
        if !self.eat(')') {
            return err("Unterminated group");
        }
        Ok(match kind {
            0 => (body, true),
            1 => (Node::Group(Box::new(body), index), true),
            // Annex B: lookaheads are quantifiable outside unicode mode.
            _ => (Node::Look { node: Box::new(body), behind, neg }, !behind && !self.u),
        })
    }

    /// `(?ims-ims:Disjunction)` after the `?` (ES2025 pattern modifiers).
    fn modifiers(&mut self, depth: usize) -> PResult<(Node, bool)> {
        const BAD: &str = "Invalid regular expression modifiers";
        let mut on: [Option<bool>; 3] = [None; 3];
        let mut adding = true;
        let mut any = false;
        loop {
            let slot = match self.bump().map(ch) {
                Some(':') => break,
                Some('-') if adding => {
                    adding = false;
                    continue;
                }
                Some('i') => 0,
                Some('m') => 1,
                Some('s') => 2,
                _ => return err("Invalid group"),
            };
            if on[slot].is_some() {
                return err(BAD);
            }
            on[slot] = Some(adding);
            any = true;
        }
        if !any {
            return err(BAD);
        }
        let saved = self.icase;
        if let Some(i) = on[0] {
            self.icase = i;
        }
        let body = self.disjunction(depth + 1);
        self.icase = saved;
        let body = body?;
        if !self.eat(')') {
            return err("Unterminated group");
        }
        Ok((Node::Mods { node: Box::new(body), icase: on[0], multiline: on[1], dot_all: on[2] }, true))
    }

    /// Up to three legacy octal digits with value <= 0o377 (Annex B).
    fn legacy_octal(&mut self) -> u32 {
        let mut v = 0u32;
        for _ in 0..3 {
            match self.peek().and_then(dec_val) {
                Some(d) if d < 8 && v * 8 + d <= 0xFF => {
                    v = v * 8 + d;
                    self.i += 1;
                }
                _ => break,
            }
        }
        v
    }

    fn push_set(&mut self, mut s: CharSet) -> usize {
        s.normalize();
        self.sets.push(s);
        self.sets.len() - 1
    }

    /// AtomEscape and `\b` / `\B`. Returns (node, quantifiable).
    fn atom_escape(&mut self) -> PResult<(Node, bool)> {
        self.i += 1;
        let Some(c) = self.peek() else { return err("\\ at end of pattern") };
        let node = match ch(c) {
            'b' => {
                self.i += 1;
                return Ok((Node::WordB(true), false));
            }
            'B' => {
                self.i += 1;
                return Ok((Node::WordB(false), false));
            }
            '1'..='9' => {
                let save = self.i;
                let n = self.digits().unwrap_or(0);
                if n <= self.total as u64 {
                    Node::BackRef(n as usize)
                } else if self.u {
                    return err("Invalid escape");
                } else {
                    self.i = save;
                    if c >= '8' as u32 {
                        self.i += 1;
                        Node::Char(c)
                    } else {
                        Node::Char(self.legacy_octal())
                    }
                }
            }
            '0' => {
                if self.peek_at(1).and_then(dec_val).is_some() {
                    if self.u {
                        return err("Invalid decimal escape");
                    }
                    Node::Char(self.legacy_octal())
                } else {
                    self.i += 1;
                    Node::Char(0)
                }
            }
            'k' if self.u || self.named => {
                self.i += 1;
                if !self.eat('<') {
                    return err("Invalid named reference");
                }
                let Ok(name) = self.group_name() else { return err("Invalid named reference") };
                let idxs: Vec<usize> = self.pre.iter().filter(|(n, _)| *n == name).map(|&(_, i)| i).collect();
                match idxs.len() {
                    0 => return err("Invalid named capture referenced"),
                    1 => Node::BackRef(idxs[0]),
                    // Duplicate names: whichever of the groups participated.
                    _ => Node::BackRefAny(idxs),
                }
            }
            'p' if self.v && self.string_property().is_some() => {
                let n = self.string_property().unwrap_or_default();
                self.i += 3 + n.len();
                self.emoji_node(&n)
            }
            _ => match self.char_escape(false)? {
                Item::Char(c) => Node::Char(c),
                Item::Set(s) => Node::Class(self.push_set(s), false),
            },
        };
        Ok((node, true))
    }

    fn class_escape(&self, x: char) -> CharSet {
        let base = match x.to_ascii_lowercase() {
            'd' => DIGIT,
            's' => SPACE,
            _ if self.u && self.icase => WORD_IU,
            _ => WORD,
        };
        let s = CharSet::of(base);
        if x.is_ascii_uppercase() { s.complement() } else { s }
    }

    /// `\p{...}` / `\P{...}` after the `p`.
    fn property(&mut self, neg: bool) -> PResult<CharSet> {
        const BAD: &str = "Invalid property name";
        if !self.eat('{') {
            return err(BAD);
        }
        let mut name = String::new();
        loop {
            match self.bump().and_then(char::from_u32) {
                Some('}') => break,
                Some(x) if x.is_ascii_alphanumeric() || x == '_' || x == '=' => name.push(x),
                _ => return err(BAD),
            }
        }
        let p = match name.split_once('=') {
            Some(("General_Category" | "gc", v)) => Prop::general_category(v),
            Some(("Script" | "sc", v)) => Prop::script(v, false),
            Some(("Script_Extensions" | "scx", v)) => Prop::script(v, true),
            Some(_) => None,
            None => Prop::general_category(&name).or_else(|| Prop::binary(&name)),
        };
        match p {
            Some(p) => Ok(CharSet { props: vec![(p, neg)], ..CharSet::default() }),
            None => err(BAD),
        }
    }

    /// CharacterEscape / ClassEscape; cursor is on the char after the backslash.
    fn char_escape(&mut self, in_class: bool) -> PResult<Item> {
        let Some(c) = self.bump() else { return err("\\ at end of pattern") };
        let x = ch(c);
        Ok(Item::Char(match x {
            'd' | 'D' | 'w' | 'W' | 's' | 'S' => return Ok(Item::Set(self.class_escape(x))),
            't' => 9,
            'n' => 10,
            'v' => 11,
            'f' => 12,
            'r' => 13,
            'b' if in_class => 8,
            '0'..='9' if in_class => {
                if self.u {
                    if x != '0' || self.peek().and_then(dec_val).is_some() {
                        return err("Invalid class escape");
                    }
                    0
                } else if x >= '8' {
                    c
                } else {
                    self.i -= 1;
                    self.legacy_octal()
                }
            }
            'c' => match self.peek().and_then(char::from_u32) {
                Some(l) if l.is_ascii_alphabetic() => {
                    self.i += 1;
                    l as u32 % 32
                }
                // Annex B: ClassControlLetter also allows digits and `_`.
                Some(l) if in_class && !self.u && (l.is_ascii_digit() || l == '_') => {
                    self.i += 1;
                    l as u32 % 32
                }
                _ if self.u => return err("Invalid unicode escape"),
                // Annex B: `\c` is a literal backslash; `c` is re-read as an atom.
                _ => {
                    self.i -= 1;
                    '\\' as u32
                }
            },
            'x' => match self.hex_n(2) {
                Some(v) => v,
                None if self.u => return err("Invalid escape"),
                None => c,
            },
            'u' => match self.u_escape(self.u) {
                Some(v) => v,
                None if self.u => return err("Invalid Unicode escape"),
                None => c,
            },
            'p' | 'P' if self.u => return Ok(Item::Set(self.property(x == 'P')?)),
            _ if self.u => {
                // IdentityEscape[+U] :: SyntaxCharacter | `/` (and `-` in classes).
                if "^$\\.*+?()[]{}|/".contains(x) || (in_class && x == '-') || (in_class && self.v && "&-!#%,:;<=>@`~".contains(x)) {
                    c
                } else {
                    return err("Invalid escape");
                }
            }
            _ => c,
        }))
    }

    /// At `p{Name}` naming a property of strings (v mode): the name.
    fn string_property(&self) -> Option<String> {
        if self.peek() != Some('p' as u32) || self.peek_at(1) != Some('{' as u32) {
            return None;
        }
        let mut name = String::new();
        let mut k = 2;
        loop {
            match self.peek_at(k).and_then(char::from_u32) {
                Some('}') => break,
                Some(x) if x.is_ascii_alphanumeric() || x == '_' => name.push(x),
                _ => return None,
            }
            k += 1;
        }
        matches!(
            name.as_str(),
            "RGI_Emoji" | "Basic_Emoji" | "Emoji_Keycap_Sequence" | "RGI_Emoji_Flag_Sequence" | "RGI_Emoji_Modifier_Sequence" | "RGI_Emoji_Tag_Sequence" | "RGI_Emoji_ZWJ_Sequence"
        )
        .then_some(name)
    }

    /// An approximation of an emoji property of strings, built from the
    /// code point properties (no sequence tables).
    fn emoji_node(&mut self, name: &str) -> Node {
        let class = |p: &mut Parser, s: CharSet| Node::Class(p.push_set(s), false);
        let opt = |n: Node| Node::Repeat { node: Box::new(n), min: 0, max: 1, greedy: true, cap_lo: 0, cap_hi: 0 };
        let pict = CharSet { props: vec![(Prop::Emoji, false)], minus: vec![CharSet::of(&[(0x23, 0x23), (0x2A, 0x2A), (0x30, 0x39)])], ..CharSet::default() };
        let pres = CharSet { props: vec![(Prop::EmojiPresentation, false)], ..CharSet::default() };
        let emod = CharSet { props: vec![(Prop::Ranges(props::EMOJI_MODIFIER), false)], ..CharSet::default() };
        // Basic: a presentation emoji, or any emoji followed by VS16.
        let basic = |p: &mut Parser| {
            let a = class(p, pres.clone());
            let b = Node::Seq(vec![class(p, pict.clone()), Node::Char(0xFE0F)]);
            Node::Alt(vec![b, a])
        };
        let keycap = |p: &mut Parser| Node::Seq(vec![class(p, CharSet::of(&[(0x23, 0x23), (0x2A, 0x2A), (0x30, 0x39)])), Node::Char(0xFE0F), Node::Char(0x20E3)]);
        let flag = |p: &mut Parser| {
            let ri = CharSet::of(&[(0x1F1E6, 0x1F1FF)]);
            Node::Seq(vec![class(p, ri.clone()), class(p, ri)])
        };
        let tag = |p: &mut Parser| {
            let tags = class(p, CharSet::of(&[(0xE0020, 0xE007E)]));
            Node::Seq(vec![Node::Char(0x1F3F4), Node::Repeat { node: Box::new(tags), min: 1, max: INF, greedy: true, cap_lo: 0, cap_hi: 0 }, Node::Char(0xE007F)])
        };
        let modseq = |p: &mut Parser| Node::Seq(vec![class(p, pict.clone()), class(p, emod.clone())]);
        // One element of a ZWJ sequence: emoji, optional VS16 or modifier.
        let elem = |p: &mut Parser| {
            let vs = opt(Node::Char(0xFE0F));
            let m = opt(class(p, emod.clone()));
            Node::Seq(vec![class(p, pict.clone()), vs, m])
        };
        let zwj = |p: &mut Parser| {
            let first = elem(p);
            let more = Node::Seq(vec![Node::Char(0x200D), elem(p)]);
            Node::Seq(vec![first, Node::Repeat { node: Box::new(more), min: 1, max: INF, greedy: true, cap_lo: 0, cap_hi: 0 }])
        };
        match name {
            "Basic_Emoji" => basic(self),
            "Emoji_Keycap_Sequence" => keycap(self),
            "RGI_Emoji_Flag_Sequence" => flag(self),
            "RGI_Emoji_Modifier_Sequence" => modseq(self),
            "RGI_Emoji_Tag_Sequence" => tag(self),
            "RGI_Emoji_ZWJ_Sequence" => zwj(self),
            _ => {
                let v = vec![tag(self), zwj(self), modseq(self), flag(self), keycap(self), basic(self)];
                Node::Alt(v)
            }
        }
    }

    /// A `v`-mode class after its `[`, as a node (strings become alternatives).
    fn class_v_node(&mut self) -> PResult<Node> {
        let (set, strings, seqs) = self.class_v(0)?;
        let cls = Node::Class(self.push_set(set), false);
        if strings.is_empty() && seqs.is_empty() {
            return Ok(cls);
        }
        // Longest strings first, then the sequences, then single characters.
        let mut strings = strings;
        strings.sort_by_key(|s| std::cmp::Reverse(s.len()));
        let mut alts: Vec<Node> = strings.into_iter().map(|s| Node::Seq(s.into_iter().map(Node::Char).collect())).collect();
        alts.extend(seqs);
        alts.push(cls);
        Ok(Node::Alt(alts))
    }

    /// ClassSetExpression (§22.2.1, v mode) after `[`, through `]`:
    /// (set, multi-character strings, string-property alternatives).
    #[allow(clippy::type_complexity)]
    fn class_v(&mut self, depth: usize) -> PResult<(CharSet, Vec<Vec<u32>>, Vec<Node>)> {
        if depth > MAX_DEPTH {
            return err("Regular expression too large");
        }
        let neg = self.eat('^');
        let mut set = CharSet::default();
        let mut strings: Vec<Vec<u32>> = Vec::new();
        let mut seqs: Vec<Node> = Vec::new();
        let at2 = |p: &Parser, a: char| p.peek() == Some(a as u32) && p.peek_at(1) == Some(a as u32);
        if self.eat(']') {
            set.negated = neg;
            return Ok((set, strings, seqs));
        }
        let first = self.class_v_operand(depth)?;
        let op = if at2(self, '-') {
            Some('-')
        } else if at2(self, '&') {
            Some('&')
        } else {
            None
        };
        if let Some(op) = op {
            let (fs, fstr, fseq) = match first {
                VOperand::Char(c) => (CharSet::of(&[(c, c)]), Vec::new(), Vec::new()),
                VOperand::Set(s, st, sq) => (s, st, sq),
            };
            if !fseq.is_empty() {
                return err("Invalid set operation in character class");
            }
            set.subs.push(fs);
            strings = fstr;
            loop {
                if self.eat(']') {
                    break;
                }
                if !at2(self, op) {
                    return err("Invalid set operation in character class");
                }
                self.i += 2;
                let (s, st, sq) = match self.class_v_operand(depth)? {
                    VOperand::Char(c) => (CharSet::of(&[(c, c)]), Vec::new(), Vec::new()),
                    VOperand::Set(s, st, sq) => (s, st, sq),
                };
                if !sq.is_empty() {
                    return err("Invalid set operation in character class");
                }
                if op == '-' {
                    strings.retain(|x| !st.contains(x));
                    set.minus.push(s);
                } else {
                    strings.retain(|x| st.contains(x));
                    set.inter.push(s);
                }
            }
        } else {
            let mut cur = Some(first);
            loop {
                let item = match cur.take() {
                    Some(it) => it,
                    None => {
                        if self.eat(']') {
                            break;
                        }
                        if at2(self, '-') || at2(self, '&') {
                            return err("Invalid set operation in character class");
                        }
                        self.class_v_operand(depth)?
                    }
                };
                match item {
                    VOperand::Char(lo) => {
                        if self.peek() == Some('-' as u32) && !at2(self, '-') {
                            self.i += 1;
                            match self.class_v_operand(depth)? {
                                VOperand::Char(hi) if hi >= lo => set.ranges.push((lo, hi)),
                                VOperand::Char(_) => return err("Range out of order in character class"),
                                _ => return err("Invalid character class"),
                            }
                        } else {
                            set.ranges.push((lo, lo));
                        }
                    }
                    VOperand::Set(s, st, sq) => {
                        set.add_set(s);
                        strings.extend(st);
                        seqs.extend(sq);
                    }
                }
            }
        }
        if neg && (!strings.is_empty() || !seqs.is_empty()) {
            return err("Negated character class may contain strings");
        }
        set.negated = neg;
        set.normalize();
        Ok((set, strings, seqs))
    }

    fn class_v_operand(&mut self, depth: usize) -> PResult<VOperand> {
        let Some(c) = self.bump() else { return err("Unterminated character class") };
        match ch(c) {
            '[' => {
                let (s, st, sq) = self.class_v(depth + 1)?;
                Ok(VOperand::Set(s, st, sq))
            }
            '\\' => {
                if self.peek() == Some('q' as u32) && self.peek_at(1) == Some('{' as u32) {
                    self.i += 2;
                    let mut set = CharSet::default();
                    let mut strings = Vec::new();
                    let mut cur: Vec<u32> = Vec::new();
                    loop {
                        let Some(x) = self.bump() else { return err("Invalid escape") };
                        match ch(x) {
                            '}' | '|' => {
                                if cur.len() == 1 {
                                    set.ranges.push((cur[0], cur[0]));
                                } else if !cur.is_empty() {
                                    strings.push(std::mem::take(&mut cur));
                                }
                                cur.clear();
                                if ch(x) == '}' {
                                    break;
                                }
                            }
                            '\\' => match self.char_escape(true)? {
                                Item::Char(c) => cur.push(c),
                                Item::Set(_) => return err("Invalid escape"),
                            },
                            _ => cur.push(x),
                        }
                    }
                    return Ok(VOperand::Set(set, strings, Vec::new()));
                }
                if let Some(name) = self.string_property() {
                    self.i += 3 + name.len();
                    let n = self.emoji_node(&name);
                    return Ok(VOperand::Set(CharSet::default(), Vec::new(), vec![n]));
                }
                Ok(match self.char_escape(true)? {
                    Item::Char(c) => VOperand::Char(c),
                    Item::Set(s) => VOperand::Set(s, Vec::new(), Vec::new()),
                })
            }
            '(' | ')' | '{' | '}' | '/' | '|' | ']' => err("Invalid character in character class"),
            '-' => err("Invalid character class"),
            x => {
                // ClassSetReservedDoublePunctuator.
                if "&!#$%*+,.:;<=>?@^`~".contains(x) && self.peek() == Some(c) {
                    return err("Invalid set operation in character class");
                }
                Ok(VOperand::Char(c))
            }
        }
    }

    fn class_atom(&mut self) -> PResult<Item> {
        match self.bump() {
            None => err("Unterminated character class"),
            Some(c) if c == '\\' as u32 => self.char_escape(true),
            Some(c) => Ok(Item::Char(c)),
        }
    }

    /// CharacterClass :: `[` `^`? ClassRanges `]`
    fn class(&mut self) -> PResult<Node> {
        self.i += 1;
        let neg = self.eat('^');
        let mut set = CharSet::default();
        fn add(set: &mut CharSet, it: Item) {
            match it {
                Item::Char(c) => set.ranges.push((c, c)),
                Item::Set(s) => set.add_set(s),
            }
        }
        loop {
            let Some(c) = self.peek() else { return err("Unterminated character class") };
            if c == ']' as u32 {
                self.i += 1;
                break;
            }
            let a = self.class_atom()?;
            let dash = self.peek() == Some('-' as u32)
                && matches!(self.peek_at(1), Some(n) if n != ']' as u32);
            if !dash {
                add(&mut set, a);
                continue;
            }
            self.i += 1;
            let b = self.class_atom()?;
            match (a, b) {
                (Item::Char(lo), Item::Char(hi)) => {
                    if lo > hi {
                        return err("Range out of order in character class");
                    }
                    set.ranges.push((lo, hi));
                }
                (a, b) => {
                    // Annex B: a class escape as a range bound makes `-` literal.
                    if self.u {
                        return err("Invalid character class");
                    }
                    add(&mut set, a);
                    set.ranges.push(('-' as u32, '-' as u32));
                    add(&mut set, b);
                }
            }
        }
        Ok(Node::Class(self.push_set(set), neg))
    }
}

// ------------------------------------------------------------------ compiler

#[derive(Clone, Copy, Debug)]
enum Inst {
    /// Single-character matchers; `back` consumes leftwards (lookbehind).
    Char { c: u32, back: bool },
    /// `c` is already canonicalized.
    CharI { c: u32, back: bool },
    Any { back: bool },
    AnyNl { back: bool },
    Class { set: u32, neg: bool, back: bool, icase: bool },
    /// Try `first`, on failure resume at `second`.
    Split { first: u32, second: u32 },
    Jmp(u32),
    Save(u32),
    /// Zero a loop counter.
    SetReg(u32),
    /// RepeatMatcher head (§22.2.2.3.1); the next instruction is `LoopEnter`.
    Loop { creg: u32, min: u32, max: u32, greedy: bool, exit: u32 },
    /// Start an iteration: remember position, clear capture slots `lo..hi`.
    LoopEnter { preg: u32, lo: u32, hi: u32 },
    /// End an iteration: empty check, count, jump to `head`.
    LoopEnd { creg: u32, min: u32, preg: u32, head: u32 },
    /// Greedy loop over the single-character matcher that follows.
    Rep1 { min: u32, max: u32, back: bool, atomic: bool },
    Look { neg: bool, cont: u32 },
    LookEnd { neg: bool },
    BackRef { group: u32, back: bool, icase: bool },
    /// Like `BackRef` for the first set group of `groups[list]`.
    BackRefAny { list: u32, back: bool, icase: bool },
    /// `^` / `$`; the flag is multiline mode.
    LineStart(bool),
    LineEnd(bool),
    /// `\b` (true) or `\B`; the second flag is ignoreCase.
    WordB(bool, bool),
    Match,
}

fn can_be_empty(n: &Node) -> bool {
    match n {
        Node::Char(_) | Node::Any | Node::Class(..) => false,
        Node::Seq(v) => v.iter().all(can_be_empty),
        Node::Alt(v) => v.iter().any(can_be_empty),
        Node::Group(n, _) | Node::Mods { node: n, .. } => can_be_empty(n),
        Node::Repeat { node, min, .. } => *min == 0 || can_be_empty(node),
        _ => true,
    }
}

fn has_group(n: &Node) -> bool {
    match n {
        Node::Group(..) => true,
        Node::Seq(v) | Node::Alt(v) => v.iter().any(has_group),
        Node::Repeat { node, .. } | Node::Look { node, .. } | Node::Mods { node, .. } => has_group(node),
        _ => false,
    }
}

/// Never consumes input and never touches captures: iterating it is idempotent.
fn zero_width_pure(n: &Node) -> bool {
    match n {
        Node::Empty | Node::LineStart | Node::LineEnd | Node::WordB(_) => true,
        Node::Seq(v) | Node::Alt(v) => v.iter().all(zero_width_pure),
        Node::Repeat { node, .. } | Node::Mods { node, .. } => zero_width_pure(node),
        Node::Look { node, .. } => !has_group(node),
        _ => false,
    }
}

struct Compiler {
    prog: Vec<Inst>,
    ref_lists: Vec<Vec<u32>>,
    nregs: u32,
    flags: Flags,
}

impl Compiler {
    fn push(&mut self, i: Inst) -> usize {
        self.prog.push(i);
        self.prog.len() - 1
    }
    fn here(&self) -> u32 {
        self.prog.len().min(NONE as usize) as u32
    }
    fn reg(&mut self) -> u32 {
        let r = self.nregs;
        self.nregs = self.nregs.saturating_add(1);
        r
    }

    fn emit(&mut self, n: &Node, back: bool) {
        match n {
            Node::Empty => {}
            Node::Char(c) => {
                let i = if self.flags.ignore_case {
                    Inst::CharI { c: canon(*c, self.flags.unicode), back }
                } else {
                    Inst::Char { c: *c, back }
                };
                self.push(i);
            }
            Node::Any => {
                self.push(if self.flags.dot_all { Inst::AnyNl { back } } else { Inst::Any { back } });
            }
            Node::Class(set, neg) => {
                let icase = self.flags.ignore_case;
                self.push(Inst::Class { set: *set as u32, neg: *neg, back, icase });
            }
            Node::Seq(v) => {
                if back {
                    v.iter().rev().for_each(|x| self.emit(x, back));
                } else {
                    v.iter().for_each(|x| self.emit(x, back));
                }
            }
            Node::Alt(v) => {
                let mut jumps = Vec::new();
                for (k, a) in v.iter().enumerate() {
                    if k + 1 == v.len() {
                        self.emit(a, back);
                        break;
                    }
                    let sp = self.push(Inst::Jmp(0));
                    self.emit(a, back);
                    jumps.push(self.push(Inst::Jmp(0)));
                    self.prog[sp] = Inst::Split { first: sp as u32 + 1, second: self.here() };
                }
                let end = self.here();
                for j in jumps {
                    self.prog[j] = Inst::Jmp(end);
                }
            }
            Node::Group(inner, idx) => {
                let (s, e) = (2 * *idx as u32, 2 * *idx as u32 + 1);
                // Backwards the group is entered at its end.
                self.push(Inst::Save(if back { e } else { s }));
                self.emit(inner, back);
                self.push(Inst::Save(if back { s } else { e }));
            }
            Node::Repeat { node, min, max, greedy, cap_lo, cap_hi } => {
                self.repeat(node, *min, *max, *greedy, *cap_lo, *cap_hi, back)
            }
            Node::Look { node, behind, neg } => {
                let l = self.push(Inst::Jmp(0));
                self.emit(node, *behind);
                self.push(Inst::LookEnd { neg: *neg });
                self.prog[l] = Inst::Look { neg: *neg, cont: self.here() };
            }
            Node::BackRef(g) => {
                let icase = self.flags.ignore_case;
                self.push(Inst::BackRef { group: *g as u32, back, icase });
            }
            Node::BackRefAny(gs) => {
                let icase = self.flags.ignore_case;
                self.ref_lists.push(gs.iter().map(|&g| g as u32).collect());
                let list = self.ref_lists.len() as u32 - 1;
                self.push(Inst::BackRefAny { list, back, icase });
            }
            Node::LineStart => {
                self.push(Inst::LineStart(self.flags.multiline));
            }
            Node::LineEnd => {
                self.push(Inst::LineEnd(self.flags.multiline));
            }
            Node::WordB(w) => {
                self.push(Inst::WordB(*w, self.flags.ignore_case));
            }
            Node::Mods { node, icase, multiline, dot_all } => {
                let saved = self.flags;
                self.flags.ignore_case = icase.unwrap_or(saved.ignore_case);
                self.flags.multiline = multiline.unwrap_or(saved.multiline);
                self.flags.dot_all = dot_all.unwrap_or(saved.dot_all);
                self.emit(node, back);
                self.flags = saved;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn repeat(
        &mut self,
        node: &Node,
        mut min: u32,
        mut max: u32,
        greedy: bool,
        cap_lo: usize,
        cap_hi: usize,
        back: bool,
    ) {
        if max == 0 {
            return;
        }
        if zero_width_pure(node) {
            // Every iteration is identical, so one is as good as many.
            min = min.min(1);
            max = max.min(1);
        }
        if min == 1 && max == 1 {
            return self.emit(node, back);
        }
        if greedy && matches!(node, Node::Char(_) | Node::Any | Node::Class(..)) {
            self.push(Inst::Rep1 { min, max, back, atomic: false });
            return self.emit(node, back);
        }
        let empty = can_be_empty(node);
        if min == 0 && max == 1 && !empty {
            let sp = self.push(Inst::Jmp(0));
            self.emit(node, back);
            let (body, end) = (sp as u32 + 1, self.here());
            self.prog[sp] = if greedy {
                Inst::Split { first: body, second: end }
            } else {
                Inst::Split { first: end, second: body }
            };
            return;
        }
        let creg = if min == 0 && max == INF { NONE } else { self.reg() };
        let preg = if empty { self.reg() } else { NONE };
        if creg != NONE {
            self.push(Inst::SetReg(creg));
        }
        let head = self.push(Inst::Jmp(0));
        self.push(Inst::LoopEnter { preg, lo: 2 * cap_lo as u32, hi: 2 * cap_hi as u32 });
        self.emit(node, back);
        self.push(Inst::LoopEnd { creg, min, preg, head: head as u32 });
        self.prog[head] = Inst::Loop { creg, min, max, greedy, exit: self.here() };
    }
}

/// What every match must start with, for `find_from`.
#[derive(Clone, Copy, Debug)]
enum First {
    Unknown,
    /// Starts with a non-multiline `^`: only index 0 can match.
    Anchored,
    /// Starts with this literal code unit.
    Unit(u16),
    /// Starts with a code unit matching the 128-bit ASCII bitmask (or any
    /// non-ASCII code unit if `non_ascii` is true).
    AsciiMask { lo: u64, hi: u64, non_ascii: bool },
}

fn mask_set(lo: &mut u64, hi: &mut u64, c: u32) {
    if c < 64 {
        *lo |= 1u64 << c;
    } else if c < 128 {
        *hi |= 1u64 << (c - 64);
    }
}

fn first_of(n: &Node, sets: &[CharSet], f: &Flags) -> First {
    match n {
        Node::Char(c) => {
            if !f.ignore_case {
                if *c > 0xFFFF {
                    First::Unit((0xD800 + ((*c - 0x10000) >> 10)) as u16)
                } else if f.unicode && (is_lead(*c) || is_trail(*c)) {
                    First::Unknown
                } else {
                    First::Unit(*c as u16)
                }
            } else if *c < 128 {
                let mut lo = 0u64;
                let mut hi = 0u64;
                let b = *c as u8;
                mask_set(&mut lo, &mut hi, b.to_ascii_lowercase() as u32);
                mask_set(&mut lo, &mut hi, b.to_ascii_uppercase() as u32);
                // In unicode mode 'k'/'s' fold with non-ASCII U+212A/U+017F.
                let non_ascii = f.unicode && matches!(b.to_ascii_lowercase(), b'k' | b's');
                First::AsciiMask { lo, hi, non_ascii }
            } else {
                First::Unknown
            }
        }
        Node::Class(idx, neg) => {
            let Some(set) = sets.get(*idx) else { return First::Unknown };
            let mut lo = 0u64;
            let mut hi = 0u64;
            for c in 0u32..128 {
                let mut m = set.has(c);
                if !m && f.ignore_case {
                    let mut buf = [0u32; 12];
                    let n = equivs(c, f.unicode, &mut buf);
                    m = buf[..n].iter().any(|&x| set.has(x));
                }
                if m != *neg {
                    mask_set(&mut lo, &mut hi, c);
                }
            }
            let ascii_only = !*neg
                && set.simple()
                && set.props.is_empty()
                && set.ranges.iter().all(|&(_, end)| end < 128)
                && !(f.ignore_case && f.unicode && (set.has(b'k' as u32) || set.has(b'K' as u32) || set.has(b's' as u32) || set.has(b'S' as u32)));
            let non_ascii = !ascii_only;
            if lo == u64::MAX && hi == u64::MAX && non_ascii {
                First::Unknown
            } else {
                First::AsciiMask { lo, hi, non_ascii }
            }
        }
        Node::LineStart if !f.multiline => First::Anchored,
        Node::Seq(v) => v.first().map_or(First::Unknown, |x| first_of(x, sets, f)),
        Node::Group(n, _) => first_of(n, sets, f),
        Node::Repeat { node, min, .. } if *min >= 1 => first_of(node, sets, f),
        Node::Alt(alts) if !alts.is_empty() => {
            let mut lo = 0u64;
            let mut hi = 0u64;
            let mut non_ascii = false;
            for a in alts {
                match first_of(a, sets, f) {
                    First::Unit(u) if u < 128 => mask_set(&mut lo, &mut hi, u as u32),
                    First::Unit(_) => non_ascii = true,
                    First::AsciiMask { lo: l, hi: h, non_ascii: na } => {
                        lo |= l;
                        hi |= h;
                        non_ascii |= na;
                    }
                    _ => return First::Unknown,
                }
            }
            if lo == u64::MAX && hi == u64::MAX && non_ascii {
                First::Unknown
            } else {
                First::AsciiMask { lo, hi, non_ascii }
            }
        }
        Node::Mods { node, icase, multiline, dot_all } => {
            let mut nf = *f;
            if let Some(v) = icase { nf.ignore_case = *v; }
            if let Some(v) = multiline { nf.multiline = *v; }
            if let Some(v) = dot_all { nf.dot_all = *v; }
            first_of(node, sets, &nf)
        }
        _ => First::Unknown,
    }
}

// ------------------------------------------------------------------------ VM

/// Backtrack stack entry: choice points interleaved with an undo log.
#[derive(Clone, Copy)]
enum Entry {
    Choice { pc: u32, pos: u32 },
    /// Restore a capture slot.
    Slot { idx: u32, old: u32 },
    /// Restore a loop register.
    Reg { idx: u32, old: u32 },
    /// A `Rep1` that may still give back characters from `cur` down to `lim`.
    Rep { pc: u32, lim: u32, cur: u32 },
    /// Lookaround barrier.
    Look { neg: bool, cont: u32, pos: u32 },
}

enum SmallU32<const N: usize> {
    Inline([u32; N], usize),
    Heap(Vec<u32>),
}

impl<const N: usize> SmallU32<N> {
    fn new(len: usize, fill: u32) -> Self {
        if len <= N {
            Self::Inline([fill; N], len)
        } else {
            Self::Heap(vec![fill; len])
        }
    }
    #[inline(always)]
    fn as_slice(&self) -> &[u32] {
        match self {
            Self::Inline(arr, len) => &arr[..*len],
            Self::Heap(v) => v.as_slice(),
        }
    }
    #[inline(always)]
    fn as_mut_slice(&mut self) -> &mut [u32] {
        match self {
            Self::Inline(arr, len) => &mut arr[..*len],
            Self::Heap(v) => v.as_mut_slice(),
        }
    }
}

struct Machine {
    slots: SmallU32<16>,
    regs: SmallU32<8>,
    stack: Vec<Entry>,
}

thread_local! {
    static REGEX_STACK: std::cell::RefCell<Vec<Entry>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A compiled regular expression.
#[derive(Clone, Copy, Debug)]
enum FastFirst {
    Any,
    Anchored,
    Unit(u16),
    AsciiRange { lo: u16, span: u16 },
    AsciiMask { lo: u64, hi: u64, non_ascii: bool },
}

#[derive(Clone, Copy, Debug)]
enum FastStep {
    Save(u8),
    LineStart,
    LineEnd,
    Char(u16),
    AsciiCharI(u16),
    AsciiClass { lo: u64, hi: u64, neg: bool, set: u16, ascii_only: bool },
    AsciiRep { lo: u64, hi: u64, neg: bool, set: u16, min: u32, max: u32, ascii_only: bool },
    CharRep { ch: u16, min: u32, max: u32 },
    AsciiCharIRep { upper: u16, min: u32, max: u32 },
}

#[derive(Clone, Debug)]
struct FastPlan {
    first: FastFirst,
    steps: Vec<FastStep>,
    ngroups: usize,
    /// When true, `steps[lead_idx]` is an atomic unbounded `AsciiRep` (all prior steps are `Save`)
    /// so on failure after it ran to `end_p`, scanning can resume at `end_p`.
    lead_unbounded: Option<usize>,
}

impl FastPlan {
    fn build(
        prog: &[Inst],
        sets: &[CharSet],
        ascii_sets: &[[u64; 4]],
        ngroups: usize,
        first: First,
    ) -> Option<FastPlan> {
        if ngroups > 15 || prog.len() > 64 {
            return None;
        }
        let mut steps = Vec::with_capacity(prog.len());
        let mut i = 0usize;
        let is_ascii_only = |set: usize, neg: bool| -> bool {
            !neg && sets[set].simple() && sets[set].props.is_empty() && sets[set].ranges.iter().all(|&(_, e)| e < 128)
        };
        while i < prog.len() {
            match prog[i] {
                Inst::Save(s) if s < 32 => {
                    steps.push(FastStep::Save(s as u8));
                    i += 1;
                }
                Inst::LineStart(false) => {
                    steps.push(FastStep::LineStart);
                    i += 1;
                }
                Inst::LineEnd(false) => {
                    steps.push(FastStep::LineEnd);
                    i += 1;
                }
                Inst::Char { c, back: false } if c <= 0xFFFF => {
                    steps.push(FastStep::Char(c as u16));
                    i += 1;
                }
                Inst::CharI { c, back: false } if c < 128 => {
                    if (b'A' as u32..=b'Z' as u32).contains(&c) {
                        steps.push(FastStep::AsciiCharI(c as u16));
                    } else {
                        steps.push(FastStep::Char(c as u16));
                    }
                    i += 1;
                }
                Inst::Class { set, neg, back: false, icase: false } => {
                    let m = ascii_sets[set as usize];
                    steps.push(FastStep::AsciiClass {
                        lo: m[0],
                        hi: m[1],
                        neg,
                        set: set as u16,
                        ascii_only: is_ascii_only(set as usize, neg),
                    });
                    i += 1;
                }
                Inst::Rep1 { min, max, back: false, atomic: true } => {
                    let body = *prog.get(i + 1)?;
                    match body {
                        Inst::Class { set, neg, back: false, icase: false } => {
                            let m = ascii_sets[set as usize];
                            steps.push(FastStep::AsciiRep {
                                lo: m[0],
                                hi: m[1],
                                neg,
                                set: set as u16,
                                min,
                                max,
                                ascii_only: is_ascii_only(set as usize, neg),
                            });
                            i += 2;
                        }
                        Inst::Char { c, back: false } if c <= 0xFFFF => {
                            steps.push(FastStep::CharRep { ch: c as u16, min, max });
                            i += 2;
                        }
                        Inst::CharI { c, back: false } if c < 128 => {
                            if (b'A' as u32..=b'Z' as u32).contains(&c) {
                                steps.push(FastStep::AsciiCharIRep { upper: c as u16, min, max });
                            } else {
                                steps.push(FastStep::CharRep { ch: c as u16, min, max });
                            }
                            i += 2;
                        }
                        _ => return None,
                    }
                }
                Inst::Match if i + 1 == prog.len() => {
                    break;
                }
                _ => return None,
            }
        }
        let fast_first = match first {
            First::Anchored => FastFirst::Anchored,
            First::Unit(u) => FastFirst::Unit(u),
            First::AsciiMask { lo, hi, non_ascii } => {
                if !non_ascii && (lo != 0 || hi != 0) {
                    // Check if the set bits form a single contiguous ASCII range (e.g. `0..=9` or `a..=z`).
                    let (first_bit, last_bit) = if lo != 0 && hi == 0 {
                        (lo.trailing_zeros(), 63 - lo.leading_zeros())
                    } else if lo == 0 && hi != 0 {
                        (64 + hi.trailing_zeros(), 64 + 63 - hi.leading_zeros())
                    } else {
                        (lo.trailing_zeros(), 64 + 63 - hi.leading_zeros())
                    };
                    let expected_count = last_bit - first_bit + 1;
                    if lo.count_ones() + hi.count_ones() == expected_count {
                        FastFirst::AsciiRange { lo: first_bit as u16, span: (last_bit - first_bit) as u16 }
                    } else {
                        FastFirst::AsciiMask { lo, hi, non_ascii }
                    }
                } else {
                    FastFirst::AsciiMask { lo, hi, non_ascii }
                }
            }
            _ => FastFirst::Any,
        };
        let mut lead_unbounded = None;
        for (si, st) in steps.iter().enumerate() {
            match st {
                FastStep::Save(_) => continue,
                FastStep::AsciiRep { min, max, .. } if *min >= 1 && *max == INF => {
                    lead_unbounded = Some(si);
                    break;
                }
                _ => break,
            }
        }
        Some(FastPlan { first: fast_first, steps, ngroups, lead_unbounded })
    }

    #[inline(always)]
    fn match_at_raw(
        &self,
        input: &[u16],
        at: usize,
        sets: &[CharSet],
        slots: &mut [u32; 32],
    ) -> Result<usize, usize> {
        let len = input.len();
        let mut p = at;
        let mut lead_end = at;
        for (si, &step) in self.steps.iter().enumerate() {
            match step {
                FastStep::Save(s) => {
                    slots[s as usize] = p as u32;
                }
                FastStep::LineStart => {
                    if p != 0 {
                        return Err(lead_end);
                    }
                }
                FastStep::LineEnd => {
                    if p != len {
                        return Err(lead_end);
                    }
                }
                FastStep::Char(ch) => {
                    if p >= len || input[p] != ch {
                        return Err(lead_end);
                    }
                    p += 1;
                }
                FastStep::AsciiCharI(upper) => {
                    if p >= len {
                        return Err(lead_end);
                    }
                    let u = input[p];
                    if u != upper && u != upper + 32 {
                        return Err(lead_end);
                    }
                    p += 1;
                }
                FastStep::AsciiClass { lo, hi, neg, set, ascii_only } => {
                    if p >= len {
                        return Err(lead_end);
                    }
                    let u = input[p];
                    let hit = if u < 64 {
                        ((lo >> u) & 1) != 0
                    } else if u < 128 {
                        ((hi >> (u - 64)) & 1) != 0
                    } else if ascii_only {
                        false
                    } else {
                        sets[set as usize].has(u as u32)
                    };
                    if hit == neg {
                        return Err(lead_end);
                    }
                    p += 1;
                }
                FastStep::AsciiRep { lo, hi, neg, set, min, max, ascii_only } => {
                    let start_p = p;
                    let max_end = if max == INF { len } else { len.min(p.saturating_add(max as usize)) };
                    if ascii_only {
                        while p < max_end {
                            let u = input[p];
                            let hit = if u < 64 {
                                ((lo >> u) & 1) != 0
                            } else if u < 128 {
                                ((hi >> (u - 64)) & 1) != 0
                            } else {
                                false
                            };
                            if !hit {
                                break;
                            }
                            p += 1;
                        }
                    } else {
                        while p < max_end {
                            let u = input[p];
                            let hit = if u < 64 {
                                ((lo >> u) & 1) != 0
                            } else if u < 128 {
                                ((hi >> (u - 64)) & 1) != 0
                            } else {
                                sets[set as usize].has(u as u32)
                            };
                            if hit == neg {
                                break;
                            }
                            p += 1;
                        }
                    }
                    if (p - start_p) < min as usize {
                        return Err(if self.lead_unbounded == Some(si) { p } else { lead_end });
                    }
                    if self.lead_unbounded == Some(si) {
                        lead_end = p;
                    }
                }
                FastStep::CharRep { ch, min, max } => {
                    let start_p = p;
                    let max_end = if max == INF { len } else { len.min(p.saturating_add(max as usize)) };
                    while p < max_end && input[p] == ch {
                        p += 1;
                    }
                    if (p - start_p) < min as usize {
                        return Err(lead_end);
                    }
                }
                FastStep::AsciiCharIRep { upper, min, max } => {
                    let start_p = p;
                    let max_end = if max == INF { len } else { len.min(p.saturating_add(max as usize)) };
                    let lower = upper + 32;
                    while p < max_end && (input[p] == upper || input[p] == lower) {
                        p += 1;
                    }
                    if (p - start_p) < min as usize {
                        return Err(lead_end);
                    }
                }
            }
        }
        Ok(p)
    }

    #[inline(always)]
    fn write_slots(&self, start: usize, end: usize, slots: &[u32; 32], out: &mut [Option<(usize, usize)>]) {
        out[0] = Some((start, end));
        for g in 1..=self.ngroups {
            let s = slots[2 * g];
            let e = slots[2 * g + 1];
            out[g] = (s != NONE && e != NONE && s <= e).then_some((s as usize, e as usize));
        }
    }

    #[inline]
    fn match_at_into(&self, input: &[u16], at: usize, sets: &[CharSet], out: &mut [Option<(usize, usize)>]) -> bool {
        let mut slots = [NONE; 32];
        if let Ok(end) = self.match_at_raw(input, at, sets, &mut slots) {
            self.write_slots(at, end, &slots, out);
            true
        } else {
            false
        }
    }

    #[inline]
    fn find_from_into(&self, input: &[u16], from: usize, sets: &[CharSet], out: &mut [Option<(usize, usize)>]) -> bool {
        let len = input.len();
        if let FastFirst::Anchored = self.first {
            return from == 0 && self.match_at_into(input, 0, sets, out);
        }
        let mut slots = [NONE; 32];
        let mut i = from;
        loop {
            match self.first {
                FastFirst::Unit(ch) => {
                    #[cfg(target_arch = "x86_64")]
                    if i + 8 <= len {
                        use std::arch::x86_64::{__m128i, _mm_cmpeq_epi16, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi16};
                        // SAFETY: x86_64 guarantees SSE2 and `i + 8 <= len == input.len()`.
                        unsafe {
                            let needle = _mm_set1_epi16(ch as i16);
                            let base = input.as_ptr();
                            while i + 8 <= len {
                                let v = _mm_loadu_si128(base.add(i) as *const __m128i);
                                let mask = _mm_movemask_epi8(_mm_cmpeq_epi16(v, needle)) as u32;
                                if mask != 0 {
                                    i += (mask.trailing_zeros() >> 1) as usize;
                                    break;
                                }
                                i += 8;
                            }
                        }
                    }
                    while i < len && input[i] != ch {
                        i += 1;
                    }
                    if i >= len {
                        return false;
                    }
                }
                FastFirst::AsciiRange { lo, span } => {
                    #[cfg(target_arch = "x86_64")]
                    if lo < 128 && (lo as u32 + span as u32) < 128 && i + 8 <= len {
                        use std::arch::x86_64::{
                            __m128i, _mm_and_si128, _mm_cmpgt_epi16, _mm_cmplt_epi16, _mm_loadu_si128, _mm_movemask_epi8,
                            _mm_set1_epi16,
                        };
                        // SAFETY: x86_64 guarantees SSE2 and `i + 8 <= len == input.len()`.
                        // Since `0 <= lo <= lo + span <= 127`, signed i16 comparisons `v > lo - 1 && v < hi + 1`
                        // are exact for all `u16` values (values `>= 0x8000` are negative i16 `<= -1 <= lo - 1`).
                        unsafe {
                            let lo_m1 = _mm_set1_epi16((lo as i16) - 1);
                            let hi_p1 = _mm_set1_epi16(((lo + span) as i16) + 1);
                            let base = input.as_ptr();
                            while i + 8 <= len {
                                let v = _mm_loadu_si128(base.add(i) as *const __m128i);
                                let hit = _mm_and_si128(_mm_cmpgt_epi16(v, lo_m1), _mm_cmplt_epi16(v, hi_p1));
                                let mask = _mm_movemask_epi8(hit) as u32;
                                if mask != 0 {
                                    i += (mask.trailing_zeros() >> 1) as usize;
                                    break;
                                }
                                i += 8;
                            }
                        }
                    }
                    while i < len && input[i].wrapping_sub(lo) > span {
                        i += 1;
                    }
                    if i >= len {
                        return false;
                    }
                }
                FastFirst::AsciiMask { lo, hi, non_ascii } => {
                    while i < len {
                        let u = input[i];
                        let hit = if u < 64 {
                            ((lo >> u) & 1) != 0
                        } else if u < 128 {
                            ((hi >> (u - 64)) & 1) != 0
                        } else {
                            non_ascii
                        };
                        if hit {
                            break;
                        }
                        i += 1;
                    }
                    if i >= len {
                        return false;
                    }
                }
                FastFirst::Any | FastFirst::Anchored => {}
            }
            match self.match_at_raw(input, i, sets, &mut slots) {
                Ok(end) => {
                    self.write_slots(i, end, &slots, out);
                    return true;
                }
                Err(skip_to) => {
                    if i >= len {
                        return false;
                    }
                    i = if skip_to > i { skip_to } else { i + 1 };
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct Regex {
    prog: Vec<Inst>,
    ref_lists: Vec<Vec<u32>>,
    sets: Vec<CharSet>,
    /// Precomputed 128-bit ASCII bitmasks per CharSet: `[lo, hi, icase_lo, icase_hi]`.
    ascii_sets: Vec<[u64; 4]>,
    ngroups: usize,
    names: Vec<(Vec<u16>, usize)>,
    nregs: usize,
    unicode: bool,
    needs_stack: bool,
    first: First,
    fast_plan: Option<FastPlan>,
}

impl Regex {
    /// `pattern` is UTF-16 code units. Err(message) is a JS SyntaxError message.
    pub fn new(pattern: &[u16], mut flags: Flags) -> Result<Regex, String> {
        let v = flags.unicode_sets;
        flags.unicode |= v;
        let s: Vec<u32> = if flags.unicode {
            char::decode_utf16(pattern.iter().copied())
                .map(|r| r.map_or_else(|e| e.unpaired_surrogate() as u32, |c| c as u32))
                .collect()
        } else {
            pattern.iter().map(|&x| x as u32).collect()
        };
        let mut p = Parser {
            s,
            i: 0,
            u: flags.unicode,
            v,
            icase: flags.ignore_case,
            named: false,
            total: 0,
            pre: Vec::new(),
            names: Vec::new(),
            name_paths: Vec::new(),
            path: Vec::new(),
            ndisj: 0,
            ngroups: 0,
            sets: Vec::new(),
        };
        p.prescan();
        let ast = p.disjunction(0)?;
        if p.i < p.s.len() {
            return err("Unmatched ')'");
        }
        let mut c = Compiler { prog: Vec::new(), ref_lists: Vec::new(), nregs: 0, flags };
        c.emit(&ast, false);
        c.push(Inst::Match);
        if c.prog.len() >= NONE as usize || c.nregs == NONE {
            return err("Regular expression too large");
        }
        let first = first_of(&ast, &p.sets, &flags);
        let ascii_sets: Vec<[u64; 4]> = p
            .sets
            .iter()
            .map(|set| {
                let (mut lo, mut hi, mut ilo, mut ihi) = (0u64, 0u64, 0u64, 0u64);
                let mut buf = [0u32; 12];
                for c in 0u32..128 {
                    let direct = set.has(c);
                    if direct {
                        mask_set(&mut lo, &mut hi, c);
                        mask_set(&mut ilo, &mut ihi, c);
                    } else {
                        let n = equivs(c, flags.unicode, &mut buf);
                        if buf[..n].iter().any(|&x| set.has(x)) {
                            mask_set(&mut ilo, &mut ihi, c);
                        }
                    }
                }
                [lo, hi, ilo, ihi]
            })
            .collect();
        // Promote greedy forward `Rep1` to `atomic: true` whenever the next non-Save instruction
        // is `Inst::Match` or a provably disjoint character/class (so no backtrack can ever succeed).
        if !flags.unicode {
            let n = c.prog.len();
            for i in 0..n {
                if let Inst::Rep1 { back: false, .. } = c.prog[i] {
                    if i + 1 >= n {
                        continue;
                    }
                    let body = c.prog[i + 1];
                    let mut next = i + 2;
                    while next < n && matches!(c.prog[next], Inst::Save(_)) {
                        next += 1;
                    }
                    if next >= n {
                        continue;
                    }
                    let disjoint = match c.prog[next] {
                        Inst::Match => true,
                        Inst::Char { c: ch, back: false } if ch < 128 => match body {
                            Inst::Class { set, neg, back: false, icase: false } => {
                                let m = ascii_sets[set as usize];
                                let hit = if ch < 64 { ((m[0] >> ch) & 1) != 0 } else { ((m[1] >> (ch - 64)) & 1) != 0 };
                                hit == neg
                            }
                            Inst::Char { c: bc, back: false } => bc != ch,
                            _ => false,
                        },
                        Inst::CharI { c: ch, back: false } if ch < 128 => match body {
                            Inst::CharI { c: bc, back: false } if bc < 128 => bc != ch,
                            Inst::Char { c: bc, back: false } if bc < 128 => canon(bc, false) != ch,
                            _ => false,
                        },
                        Inst::Class { set: s2, neg: false, back: false, icase: false } => match body {
                            Inst::Class { set: s1, neg: false, back: false, icase: false } => {
                                let m1 = ascii_sets[s1 as usize];
                                let m2 = ascii_sets[s2 as usize];
                                (m1[0] & m2[0]) == 0
                                    && (m1[1] & m2[1]) == 0
                                    && p.sets[s1 as usize].simple()
                                    && p.sets[s1 as usize].props.is_empty()
                                    && p.sets[s1 as usize].ranges.iter().all(|&(_, e)| e < 128)
                                    && p.sets[s2 as usize].simple()
                                    && p.sets[s2 as usize].props.is_empty()
                                    && p.sets[s2 as usize].ranges.iter().all(|&(_, e)| e < 128)
                            }
                            _ => false,
                        },
                        _ => false,
                    };
                    if disjoint {
                        if let Inst::Rep1 { atomic, .. } = &mut c.prog[i] {
                            *atomic = true;
                        }
                    }
                }
            }
        }
        let needs_stack = c.prog.iter().any(|inst| {
            !matches!(
                inst,
                Inst::Rep1 { atomic: true, .. }
                    | Inst::Char { .. }
                    | Inst::CharI { .. }
                    | Inst::Any { .. }
                    | Inst::AnyNl { .. }
                    | Inst::Class { .. }
                    | Inst::Save(_)
                    | Inst::LineStart(_)
                    | Inst::LineEnd(_)
                    | Inst::WordB(_, _)
                    | Inst::Match
            )
        });
        let fast_plan = if !flags.unicode && !needs_stack {
            FastPlan::build(&c.prog, &p.sets, &ascii_sets, p.ngroups, first)
        } else {
            None
        };
        Ok(Regex {
            prog: c.prog,
            ref_lists: c.ref_lists,
            sets: p.sets,
            ascii_sets,
            ngroups: p.ngroups,
            names: p.names,
            nregs: c.nregs as usize,
            unicode: flags.unicode,
            needs_stack,
            first,
            fast_plan,
        })
    }

    /// Number of capture groups, not counting group 0.
    pub fn group_count(&self) -> usize {
        self.ngroups
    }

    /// Number of capturing groups (excluding group 0).
    #[inline]
    pub fn ngroups(&self) -> usize {
        self.ngroups
    }

    /// (name, group index) for named groups, in pattern order. Names as UTF-16.
    pub fn group_names(&self) -> &[(Vec<u16>, usize)] {
        &self.names
    }

    /// Try to match starting exactly at index `at` (no scanning).
    pub fn match_at(&self, input: &[u16], at: usize) -> Result<Option<Captures>, MatchError> {
        if at > input.len() {
            return Ok(None);
        }
        if let Some(plan) = &self.fast_plan {
            let mut caps = [None; 16];
            if plan.match_at_into(input, at, &self.sets, &mut caps[..self.ngroups + 1]) {
                return Ok(Some(caps[..self.ngroups + 1].to_vec()));
            }
            return Ok(None);
        }
        let mut m = self.machine(input)?;
        let mut steps = 0;
        let res = self.run_raw(input, at, &mut m, &mut steps)?;
        let out = res.map(|(a, b)| self.extract_caps(&m, a, b));
        Self::put_stack(m.stack);
        Ok(out)
    }

    /// Like `match_at`, writing captures into caller-provided `out` (length >= `ngroups + 1`)
    /// without heap-allocating a `Captures` vector.
    pub fn match_at_into(&self, input: &[u16], at: usize, out: &mut [Option<(usize, usize)>]) -> Result<bool, MatchError> {
        if at > input.len() {
            return Ok(false);
        }
        if let Some(plan) = &self.fast_plan {
            return Ok(plan.match_at_into(input, at, &self.sets, out));
        }
        let mut m = self.machine(input)?;
        let mut steps = 0;
        let res = self.run_raw(input, at, &mut m, &mut steps)?;
        let hit = if let Some((a, b)) = res {
            self.write_caps(&m, a, b, out);
            true
        } else {
            false
        };
        Self::put_stack(m.stack);
        Ok(hit)
    }

    /// Scan forward from `from` for the first match.
    pub fn find_from(&self, input: &[u16], from: usize) -> Result<Option<Captures>, MatchError> {
        if from > input.len() {
            return Ok(None);
        }
        if let Some(plan) = &self.fast_plan {
            let mut caps = [None; 16];
            if plan.find_from_into(input, from, &self.sets, &mut caps[..self.ngroups + 1]) {
                return Ok(Some(caps[..self.ngroups + 1].to_vec()));
            }
            return Ok(None);
        }
        let mut m = self.machine(input)?;
        let res = self.find_from_raw(input, from, &mut m)?;
        let out = res.map(|(a, b)| self.extract_caps(&m, a, b));
        Self::put_stack(m.stack);
        Ok(out)
    }

    /// Like `find_from`, writing captures into caller-provided `out` (length >= `ngroups + 1`)
    /// without heap-allocating a `Captures` vector.
    pub fn find_from_into(&self, input: &[u16], from: usize, out: &mut [Option<(usize, usize)>]) -> Result<bool, MatchError> {
        if from > input.len() {
            return Ok(false);
        }
        if let Some(plan) = &self.fast_plan {
            return Ok(plan.find_from_into(input, from, &self.sets, out));
        }
        let mut m = self.machine(input)?;
        let res = self.find_from_raw(input, from, &mut m)?;
        let hit = if let Some((a, b)) = res {
            self.write_caps(&m, a, b, out);
            true
        } else {
            false
        };
        Self::put_stack(m.stack);
        Ok(hit)
    }

    #[inline]
    fn extract_caps(&self, m: &Machine, a: usize, b: usize) -> Captures {
        let mut out: Captures = Vec::with_capacity(self.ngroups + 1);
        out.push(Some((a, b)));
        let slots = m.slots.as_slice();
        for g in 1..=self.ngroups {
            let (s, e) = (slots[2 * g], slots[2 * g + 1]);
            out.push((s != NONE && e != NONE && s <= e).then_some((s as usize, e as usize)));
        }
        out
    }

    #[inline]
    fn write_caps(&self, m: &Machine, a: usize, b: usize, out: &mut [Option<(usize, usize)>]) {
        out[0] = Some((a, b));
        let slots = m.slots.as_slice();
        for g in 1..=self.ngroups {
            let (s, e) = (slots[2 * g], slots[2 * g + 1]);
            out[g] = (s != NONE && e != NONE && s <= e).then_some((s as usize, e as usize));
        }
    }

    fn find_from_raw(&self, input: &[u16], from: usize, m: &mut Machine) -> Result<Option<(usize, usize)>, MatchError> {
        // One budget for the whole scan.
        let mut steps = 0;
        if let First::Anchored = self.first {
            return if from == 0 { self.run_raw(input, 0, m, &mut steps) } else { Ok(None) };
        }
        // A pattern that starts with a greedy unbounded single-character loop
        // (`a*b`, `\s+$`, `.*foo`): when the match from i fails after the
        // loop ran to j, a start in (i, j] reaches the same loop ends with the
        // same (empty) captures, so it fails too. Skipping them keeps the
        // scan linear instead of quadratic in the length of the run.
        let lead = match self.prog[..] {
            [Inst::Rep1 { max: INF, back: false, .. }, body, ..] => Some(body),
            _ => None,
        };
        let mut i = from;
        loop {
            match self.first {
                First::Unit(u) => match input[i..].iter().position(|&x| x == u) {
                    Some(k) => i += k,
                    None => return Ok(None),
                },
                First::AsciiMask { lo, hi, non_ascii } => {
                    let rest = &input[i..];
                    let mut k = 0;
                    while k < rest.len() {
                        let u = rest[k];
                        let hit = if u < 64 {
                            ((lo >> u) & 1) != 0
                        } else if u < 128 {
                            ((hi >> (u - 64)) & 1) != 0
                        } else {
                            non_ascii
                        };
                        if hit {
                            break;
                        }
                        k += 1;
                    }
                    if k == rest.len() {
                        return Ok(None);
                    }
                    i += k;
                }
                _ => {}
            }
            if let Some(r) = self.run_raw(input, i, m, &mut steps)? {
                return Ok(Some(r));
            }
            if let Some(body) = lead {
                while let Some(np) = self.one(body, input, i) {
                    i = np;
                }
            }
            let Some(&c) = input.get(i) else { return Ok(None) };
            // AdvanceStringIndex (§22.2.7.3)
            let pair = self.unicode
                && is_lead(c as u32)
                && input.get(i + 1).is_some_and(|&t| is_trail(t as u32));
            i += if pair { 2 } else { 1 };
        }
    }

    #[inline]
    fn take_stack() -> Vec<Entry> {
        REGEX_STACK.with(|s| {
            let mut v = std::mem::take(&mut *s.borrow_mut());
            v.clear();
            v
        })
    }

    #[inline]
    fn put_stack(mut v: Vec<Entry>) {
        if v.capacity() > 0 && v.capacity() <= 4096 {
            v.clear();
            let _ = REGEX_STACK.try_with(|s| {
                if let Ok(mut slot) = s.try_borrow_mut() {
                    if slot.capacity() < v.capacity() {
                        *slot = v;
                    }
                }
            });
        }
    }

    fn machine(&self, input: &[u16]) -> Result<Machine, MatchError> {
        // Positions are stored as u32.
        if input.len() >= NONE as usize {
            return Err(MatchError::StepLimit);
        }
        Ok(Machine {
            slots: SmallU32::new(2 * (self.ngroups + 1), NONE),
            regs: SmallU32::new(self.nregs, 0),
            stack: if self.needs_stack { Self::take_stack() } else { Vec::new() },
        })
    }

    /// Next character in the given direction and the position after it.
    #[inline]
    fn read(&self, input: &[u16], pos: usize, back: bool) -> Option<(u32, usize)> {
        if !back {
            let c = *input.get(pos)? as u32;
            if self.unicode && is_lead(c)
                && let Some(&t) = input.get(pos + 1)
                    && is_trail(t as u32) {
                        return Some((combine(c, t as u32), pos + 2));
                    }
            Some((c, pos + 1))
        } else {
            let p = pos.checked_sub(1)?;
            let c = *input.get(p)? as u32;
            if self.unicode && is_trail(c) && p > 0
                && let Some(&l) = input.get(p - 1)
                    && is_lead(l as u32) {
                        return Some((combine(l as u32, c), p - 1));
                    }
            Some((c, p))
        }
    }

    /// CharacterSetMatcher membership incl. ignoreCase (§22.2.2.7.1).
    fn class_has(&self, set: &CharSet, c: u32, icase: bool) -> bool {
        if set.has(c) {
            return true;
        }
        if !icase {
            return false;
        }
        let mut buf = [0u32; 12];
        let n = equivs(c, self.unicode, &mut buf);
        buf[..n].iter().any(|&x| set.has(x))
    }

    /// Runs a single-character matcher; returns the new position.
    #[inline]
    fn one(&self, inst: Inst, input: &[u16], pos: usize) -> Option<usize> {
        match inst {
            Inst::Char { c, back } => {
                let (x, np) = self.read(input, pos, back)?;
                (x == c).then_some(np)
            }
            Inst::CharI { c, back } => {
                let (x, np) = self.read(input, pos, back)?;
                (x == c || canon(x, self.unicode) == c).then_some(np)
            }
            Inst::Any { back } => {
                let (x, np) = self.read(input, pos, back)?;
                (!is_line_term(x)).then_some(np)
            }
            Inst::AnyNl { back } => self.read(input, pos, back).map(|r| r.1),
            Inst::Class { set, neg, back, icase } => {
                let (x, np) = self.read(input, pos, back)?;
                let idx = set as usize;
                let hit = if x < 128 {
                    let m = *self.ascii_sets.get(idx)?;
                    let bits = if icase {
                        if x < 64 { m[2] >> x } else { m[3] >> (x - 64) }
                    } else if x < 64 {
                        m[0] >> x
                    } else {
                        m[1] >> (x - 64)
                    };
                    (bits & 1) != 0
                } else {
                    let s = self.sets.get(idx)?;
                    self.class_has(s, x, icase)
                };
                (hit != neg).then_some(np)
            }
            _ => None,
        }
    }

    fn is_word(&self, u: u16, icase: bool) -> bool {
        u < 128 && (u as u8 == b'_' || (u as u8).is_ascii_alphanumeric())
            || (self.unicode && icase && (u == 0x17F || u == 0x212A))
    }

    /// BackreferenceMatcher (§22.2.2.10): compares the capture `s..e` with the
    /// input next to `pos`; returns the new position.
    fn backref(&self, input: &[u16], s: usize, e: usize, pos: usize, back: bool, icase: bool) -> Option<usize> {
        let len = e.checked_sub(s)?;
        let (from, to) = if back { (pos.checked_sub(len)?, pos) } else { (pos, pos.checked_add(len)?) };
        let (cap, cand) = (input.get(s..e)?, input.get(from..to)?);
        if !icase {
            if cap != cand {
                return None;
            }
        } else if !self.unicode {
            if !cap.iter().zip(cand).all(|(&a, &b)| a == b || canon(a as u32, false) == canon(b as u32, false)) {
                return None;
            }
        } else {
            let mut i = 0;
            while i < len {
                let (a, na) = self.read(cap, i, false)?;
                let (b, nb) = self.read(cand, i, false)?;
                if na != nb || canon(a, true) != canon(b, true) {
                    return None;
                }
                i = na;
            }
        }
        // In unicode mode the candidate must not split a surrogate pair.
        if self.unicode && len > 0 {
            let split = |i: usize| {
                i > 0
                    && i < input.len()
                    && is_lead(input[i - 1] as u32)
                    && is_trail(input[i] as u32)
            };
            if split(if back { from } else { to }) {
                return None;
            }
        }
        Some(if back { from } else { to })
    }

    /// The backtracking VM. `steps` accumulates across calls of one scan.
    /// Returns `Some((start, end))` on match (capture slots remain in `m.slots`).
    fn run_raw(
        &self,
        input: &[u16],
        at: usize,
        m: &mut Machine,
        steps: &mut u64,
    ) -> Result<Option<(usize, usize)>, MatchError> {
        let limit = STEP_LIMIT.saturating_add(16u64.saturating_mul(input.len() as u64));
        let prog = &self.prog[..];
        let slots = m.slots.as_mut_slice();
        let regs = m.regs.as_mut_slice();
        let stack = &mut m.stack;
        slots.fill(NONE);
        stack.clear();
        let (mut pc, mut pos) = (0usize, at);

        macro_rules! push {
            ($e:expr) => {{
                if stack.len() >= MAX_STACK {
                    return Err(MatchError::StepLimit);
                }
                stack.push($e);
            }};
        }
        macro_rules! step {
            () => {{
                *steps += 1;
                if *steps > limit {
                    return Err(MatchError::StepLimit);
                }
            }};
        }

        loop {
            let Some(&inst) = prog.get(pc) else { return Ok(None) };
            let ok = match inst {
                Inst::Char { .. }
                | Inst::CharI { .. }
                | Inst::Any { .. }
                | Inst::AnyNl { .. }
                | Inst::Class { .. } => match self.one(inst, input, pos) {
                    Some(np) => {
                        pos = np;
                        pc += 1;
                        true
                    }
                    None => false,
                },
                Inst::Split { first, second } => {
                    push!(Entry::Choice { pc: second, pos: pos as u32 });
                    pc = first as usize;
                    true
                }
                Inst::Jmp(t) => {
                    pc = t as usize;
                    true
                }
                Inst::Save(s) => {
                    if !stack.is_empty() {
                        push!(Entry::Slot { idx: s, old: slots[s as usize] });
                    }
                    slots[s as usize] = pos as u32;
                    pc += 1;
                    true
                }
                Inst::SetReg(r) => {
                    if !stack.is_empty() {
                        push!(Entry::Reg { idx: r, old: regs[r as usize] });
                    }
                    regs[r as usize] = 0;
                    pc += 1;
                    true
                }
                Inst::Loop { creg, min, max, greedy, exit } => {
                    let n = if creg == NONE { 0 } else { regs[creg as usize] };
                    if n < min {
                        pc += 1;
                    } else if n >= max {
                        pc = exit as usize;
                    } else if greedy {
                        push!(Entry::Choice { pc: exit, pos: pos as u32 });
                        pc += 1;
                    } else {
                        push!(Entry::Choice { pc: pc as u32 + 1, pos: pos as u32 });
                        pc = exit as usize;
                    }
                    true
                }
                Inst::LoopEnter { preg, lo, hi } => {
                    if preg != NONE {
                        push!(Entry::Reg { idx: preg, old: regs[preg as usize] });
                        regs[preg as usize] = pos as u32;
                    }
                    // RepeatMatcher step 4: reset the captures inside the atom.
                    for s in lo..hi {
                        if let Some(v) = slots.get_mut(s as usize)
                            && *v != NONE {
                                push!(Entry::Slot { idx: s, old: *v });
                                *v = NONE;
                            }
                    }
                    pc += 1;
                    true
                }
                Inst::LoopEnd { creg, min, preg, head } => {
                    step!();
                    let n = if creg == NONE { 0 } else { regs[creg as usize] };
                    // RepeatMatcher step 2.b: an optional iteration must not be empty.
                    if preg != NONE && n >= min && regs[preg as usize] == pos as u32 {
                        false
                    } else {
                        if creg != NONE {
                            push!(Entry::Reg { idx: creg, old: n });
                            regs[creg as usize] = n.saturating_add(1);
                        }
                        pc = head as usize;
                        true
                    }
                }
                Inst::Rep1 { min, max, atomic, .. } => {
                    let Some(&body) = prog.get(pc + 1) else { return Ok(None) };
                    let (mut n, mut p, mut lim) = (0u32, pos, pos);
                    // Tight ASCII-class loop for non-unicode forward `\d+`, `\w+`, `\s+`, `[a-z]+`, etc.
                    if !self.unicode {
                        if let Inst::Class { set, neg, back: false, icase: false } = body {
                            let m_bits = self.ascii_sets[set as usize];
                            let (lo, hi) = (m_bits[0], m_bits[1]);
                            let ilen = input.len();
                            while n < max && p < ilen {
                                let u = input[p];
                                let hit = if u < 64 {
                                    ((lo >> u) & 1) != 0
                                } else if u < 128 {
                                    ((hi >> (u - 64)) & 1) != 0
                                } else {
                                    self.class_has(&self.sets[set as usize], u as u32, false)
                                };
                                if hit == neg {
                                    break;
                                }
                                p += 1;
                                n += 1;
                                if n == min {
                                    lim = p;
                                }
                            }
                            if n < min {
                                false
                            } else {
                                if !atomic && p != lim {
                                    push!(Entry::Rep { pc: pc as u32, lim: lim as u32, cur: p as u32 });
                                }
                                pos = p;
                                pc += 2;
                                true
                            }
                        } else {
                            while n < max {
                                match self.one(body, input, p) {
                                    Some(np) => {
                                        p = np;
                                        n += 1;
                                        if n == min {
                                            lim = p;
                                        }
                                    }
                                    None => break,
                                }
                            }
                            if n < min {
                                false
                            } else {
                                if !atomic && p != lim {
                                    push!(Entry::Rep { pc: pc as u32, lim: lim as u32, cur: p as u32 });
                                }
                                pos = p;
                                pc += 2;
                                true
                            }
                        }
                    } else {
                        while n < max {
                            match self.one(body, input, p) {
                                Some(np) => {
                                    p = np;
                                    n += 1;
                                    if n == min {
                                        lim = p;
                                    }
                                }
                                None => break,
                            }
                        }
                        if n < min {
                            false
                        } else {
                            if !atomic && p != lim {
                                push!(Entry::Rep { pc: pc as u32, lim: lim as u32, cur: p as u32 });
                            }
                            pos = p;
                            pc += 2;
                            true
                        }
                    }
                }
                Inst::Look { neg, cont } => {
                    push!(Entry::Look { neg, cont, pos: pos as u32 });
                    pc += 1;
                    true
                }
                Inst::LookEnd { neg } => {
                    // The nearest barrier belongs to this lookaround.
                    let Some(bi) = stack.iter().rposition(|e| matches!(e, Entry::Look { .. }))
                    else {
                        return Ok(None);
                    };
                    if neg {
                        // Body matched: undo everything, then fail.
                        while stack.len() > bi {
                            match stack.pop() {
                                Some(Entry::Slot { idx, old }) => slots[idx as usize] = old,
                                Some(Entry::Reg { idx, old }) => regs[idx as usize] = old,
                                _ => {}
                            }
                        }
                        false
                    } else {
                        // Body matched: drop its choice points (atomic), keep the undo log.
                        if let Entry::Look { pos: q, .. } = stack[bi] {
                            pos = q as usize;
                        }
                        let mut w = bi;
                        for r in bi + 1..stack.len() {
                            if matches!(stack[r], Entry::Slot { .. } | Entry::Reg { .. }) {
                                stack[w] = stack[r];
                                w += 1;
                            }
                        }
                        stack.truncate(w);
                        pc += 1;
                        true
                    }
                }
                Inst::BackRef { .. } | Inst::BackRefAny { .. } => {
                    let (group, back, icase) = match inst {
                        Inst::BackRef { group, back, icase } => (group, back, icase),
                        Inst::BackRefAny { list, back, icase } => {
                            let gs = self.ref_lists.get(list as usize).map(|v| v.as_slice()).unwrap_or(&[]);
                            let set = gs.iter().copied().find(|&g| slots.get(2 * g as usize).is_some_and(|&s| s != NONE) && slots.get(2 * g as usize + 1).is_some_and(|&e| e != NONE));
                            (set.unwrap_or(0), back, icase)
                        }
                        _ => unreachable!(),
                    };
                    if group == 0 {
                        pc += 1;
                        continue;
                    }
                    let g = 2 * group as usize;
                    match (slots.get(g).copied(), slots.get(g + 1).copied()) {
                        (Some(s), Some(e)) if s != NONE && e != NONE => {
                            match self.backref(input, s as usize, e as usize, pos, back, icase) {
                                Some(np) => {
                                    pos = np;
                                    pc += 1;
                                    true
                                }
                                None => false,
                            }
                        }
                        // An undefined capture matches the empty string.
                        _ => {
                            pc += 1;
                            true
                        }
                    }
                }
                Inst::LineStart(multiline) => {
                    let ok = pos == 0
                        || (multiline
                            && input.get(pos - 1).is_some_and(|&c| is_line_term(c as u32)));
                    pc += 1;
                    ok
                }
                Inst::LineEnd(multiline) => {
                    let ok = pos >= input.len()
                        || (multiline && is_line_term(input[pos] as u32));
                    pc += 1;
                    ok
                }
                Inst::WordB(want, icase) => {
                    let a = pos > 0 && input.get(pos - 1).is_some_and(|&c| self.is_word(c, icase));
                    let b = input.get(pos).is_some_and(|&c| self.is_word(c, icase));
                    pc += 1;
                    (a != b) == want
                }
                Inst::Match => {
                    return Ok(Some((at.min(pos), at.max(pos))));
                }
            };
            if ok {
                continue;
            }
            // Backtrack: unwind the undo log to the most recent choice point.
            loop {
                match stack.pop() {
                    None => return Ok(None),
                    Some(Entry::Slot { idx, old }) => slots[idx as usize] = old,
                    Some(Entry::Reg { idx, old }) => regs[idx as usize] = old,
                    Some(Entry::Choice { pc: p, pos: q }) => {
                        step!();
                        pc = p as usize;
                        pos = q as usize;
                        break;
                    }
                    Some(Entry::Rep { pc: p, lim, cur }) => {
                        step!();
                        let (lim, cur) = (lim as usize, cur as usize);
                        let back = matches!(prog.get(p as usize), Some(Inst::Rep1 { back: true, .. }));
                        let unit = |i: usize| input.get(i).map_or(0, |&c| c as u32);
                        // Give back one character (one code point in unicode mode).
                        let new = if !back {
                            if self.unicode
                                && cur >= lim + 2
                                && is_trail(unit(cur - 1))
                                && is_lead(unit(cur - 2))
                            {
                                cur - 2
                            } else {
                                cur.saturating_sub(1)
                            }
                        } else if self.unicode
                            && cur + 2 <= lim
                            && is_lead(unit(cur))
                            && is_trail(unit(cur + 1))
                        {
                            cur + 2
                        } else {
                            cur + 1
                        };
                        if new != lim {
                            // Reuses the slot just popped, so no capacity check.
                            stack.push(Entry::Rep { pc: p, lim: lim as u32, cur: new as u32 });
                        }
                        pos = new;
                        pc = p as usize + 2;
                        break;
                    }
                    Some(Entry::Look { neg, cont, pos: q }) => {
                        // Body failed: a negative lookaround succeeds.
                        if neg {
                            pc = cont as usize;
                            pos = q as usize;
                            break;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }
    fn re(p: &str, f: &str) -> Regex {
        match Regex::new(&u(p), Flags::parse(&u(f)).expect("flags")) {
            Ok(r) => r,
            Err(e) => panic!("/{p}/{f} failed to compile: {e}"),
        }
    }
    /// Syntax error message for a pattern that must not compile.
    fn e(p: &str, f: &str) -> String {
        match Regex::new(&u(p), Flags::parse(&u(f)).expect("flags")) {
            Ok(_) => panic!("/{p}/{f} should be a syntax error"),
            Err(m) => m,
        }
    }
    fn show(input: &[u16], caps: Option<Captures>) -> String {
        match caps {
            None => "NOMATCH".into(),
            Some(c) => c
                .iter()
                .map(|g| match g {
                    Some((s, e)) => String::from_utf16_lossy(&input[*s..*e]),
                    None => "~".into(),
                })
                .collect::<Vec<_>>()
                .join("|"),
        }
    }
    /// First match from index 0; captures joined by `|`, undefined as `~`.
    #[track_caller]
    fn t(p: &str, f: &str, input: &str, want: &str) {
        let inp = u(input);
        let got = show(&inp, re(p, f).find_from(&inp, 0).expect("step limit"));
        assert_eq!(got, want, "/{p}/{f} on {input:?}");
    }
    /// Span of the first match from index 0.
    fn span(p: &str, f: &str, input: &[u16]) -> Option<(usize, usize)> {
        re(p, f).find_from(input, 0).expect("step limit").and_then(|c| c[0])
    }

    #[test]
    fn flags() {
        let f = Flags::parse(&u("dgimsuy")).unwrap();
        assert!(f.global && f.ignore_case && f.multiline && f.dot_all);
        assert!(f.unicode && f.sticky && f.has_indices);
        assert!(Flags::parse(&u("gg")).is_none());
        assert!(Flags::parse(&u("x")).is_none());
        assert!(Flags::parse(&u("")).is_some());
        assert!(!Flags::parse(&u("g")).unwrap().ignore_case);
    }

    #[test]
    fn unicode_sets() {
        t("[\\p{L}--[a-z]]", "v", "aB", "B");
        t("[\\p{L}&&\\p{ASCII}]+", "v", "\u{e9}ab", "ab");
        t("[[a-z]--[aeiou]]+", "v", "hello", "h");
        t("[^[a-c][x-z]]", "v", "abxm", "m");
        t("[\\q{abc|d}x]+", "v", "-abcxd", "abcxd");
        t("[\\q{abc}a]", "v", "abc", "abc");
        t("[\\w--\\d]+", "vi", "12Kk", "Kk");
        t("^\\p{RGI_Emoji}$", "v", "\u{1F44D}\u{1F3FD}", "\u{1F44D}\u{1F3FD}");
        t("^[\\p{RGI_Emoji}x]", "v", "\u{1F1F8}\u{1F1EA}", "\u{1F1F8}\u{1F1EA}");
        t("[\\-\\&]", "v", "a&", "&");
        assert!(Flags::parse(&u("uv")).is_none());
        assert_eq!(e("[a&&&b]", "v"), "Invalid set operation in character class");
        assert_eq!(e("[a--b&&c]", "v"), "Invalid set operation in character class");
        assert_eq!(e("[(]", "v"), "Invalid character in character class");
        assert_eq!(e("[^\\q{ab}]", "v"), "Negated character class may contain strings");
        assert_eq!(e("[a-\\d]", "v"), "Invalid character class");
    }

    #[test]
    fn duplicate_named_groups() {
        t("(?<y>a)|(?<y>b)", "", "b", "b|~|b");
        t("(?:(?<n>\\d)x|(?<n>\\w)y)\\k<n>", "", "ayaa 1x1", "aya|~|a");
        t("(?:(?<n>a)|(?<n>b))\\k<n>", "", "abb", "bb|~|b");
        t("(?:(?<n>a)|b(?:(?<n>c)|(?<n>d)))", "", "bd", "bd|~|~|d");
        let r = re("(?<y>a)|(?<y>b)", "");
        assert_eq!(r.group_names().len(), 2);
        assert_eq!(e("(?<y>a)(?<y>b)", ""), "Duplicate capture group name");
        assert_eq!(e("(?:(?<y>a)|b)(?<y>c)", ""), "Duplicate capture group name");
        assert_eq!(e("(?<y>a(?<y>b)|c)", ""), "Duplicate capture group name");
    }

    #[test]
    fn modifiers() {
        t("(?i:a)b", "", "AbAB", "Ab");
        t("(?i:a)b", "", "AB", "NOMATCH");
        t("a(?-i:b)", "i", "ABAb", "Ab");
        t("(?i:[a-c]+)x", "", "CBAx", "CBAx");
        t("(?i:\\w)\\1", "", "aA", "NOMATCH");
        t("(a)(?i:\\1)", "", "aA", "aA|a");
        t("(?m:^b)", "", "a\nb", "b");
        t("^b", "", "a\nb", "NOMATCH");
        t("(?s:a.b)|a.c", "", "a\nc a\nb", "a\nb");
        t("(?s-i:a.)B", "i", "A\nb a\nb", "a\nb");
        t("(?i-ms:x)", "ms", "X", "X");
        assert_eq!(e("(?ii:a)", ""), "Invalid regular expression modifiers");
        assert_eq!(e("(?i-i:a)", ""), "Invalid regular expression modifiers");
        assert_eq!(e("(?-:a)", ""), "Invalid regular expression modifiers");
        assert_eq!(e("(?i)", ""), "Invalid group");
        assert_eq!(e("(?x:a)", ""), "Invalid group");
    }

    #[test]
    fn basics() {
        t("abc", "", "xabcx", "abc");
        t("", "", "abc", "");
        t("a|ab", "", "abc", "a");
        t("ab|a", "", "abc", "ab");
        t("a||b", "", "b", "");
        t("abc", "", "ab", "NOMATCH");
        t("(a+)(b+)?", "", "aab", "aab|aa|b");
        t("(a+)(b+)?", "", "aac", "aa|aa|~");
        t("(a)|(b)", "", "b", "b|~|b");
        t("(?:a|b)+", "", "abbac", "abba");
        t("(a|ab)(c|bcd)(d*)", "", "abcd", "abcd|a|bcd|");
        t("((a)|(b))*", "", "ab", "ab|b|~|b");
        t(r"(\d{1,3})(?:,(\d{3}))*", "", "12,345,678", "12,345,678|12|678");
        assert_eq!(re("(a)(?:b)(?<n>c)(?=(d))", "").group_count(), 3);
        assert_eq!(re("abc", "").group_count(), 0);
    }

    #[test]
    fn quantifiers() {
        t("a*", "", "aaa", "aaa");
        t("a*?", "", "aaa", "");
        t("a+?", "", "aaa", "a");
        t("a??", "", "a", "");
        t("a?", "", "a", "a");
        t("a{2}", "", "aaaa", "aa");
        t("a{2,}", "", "aaaa", "aaaa");
        t("a{2,3}", "", "aaaa", "aaa");
        t("a{2,3}?", "", "aaaa", "aa");
        t("a{0}b", "", "ab", "b");
        t("(a){0}b", "", "ab", "b|~");
        t("a{3}", "", "aa", "NOMATCH");
        t("<.*>", "", "<a><b>", "<a><b>");
        t("<.*?>", "", "<a><b>", "<a>");
        t("(a+?)(a*)", "", "aaa", "aaa|a|aa");
        t("(?:a+)+b", "", "aaab", "aaab");
        t("(a{1,2}){2}", "", "aaa", "aaa|a");
        t("(a|ab)+?c", "", "aabc", "aabc|ab");
        t("a{2,3}?b?", "", "aaab", "aa");
        t("(?:ab){2,3}", "", "abababab", "ababab");
        t("(?:ab){2,3}?", "", "abababab", "abab");
        t("(?:ab){2,}c", "", "ababab", "NOMATCH");
        t("x(?:ab)??a", "", "xaba", "xa");
        t("a[a-z]{2,4}", "", "abcdefghi", "abcde");
        t("a[a-z]{2,4}?", "", "abcdefghi", "abc");
        t("(aa|aabaac|ba|b|c)*", "", "aabaac", "aaba|ba");
        t("(z)((a+)?(b+)?(c))*", "", "zaacbbbcac", "zaacbbbcac|z|ac|a|~|c");
        t("[ab]*?c", "", "abac", "abac");
        t(".*b", "", "aabab", "aabab");
        t(".{2,}?b", "", "aabab", "aab");
    }

    #[test]
    fn empty_loops() {
        t("(a*)*", "", "b", "|~");
        t("(a*)+", "", "b", "|");
        t("(a*)*", "", "aa", "aa|aa");
        t("(?:a*)*", "", "aab", "aa");
        t("()*", "", "a", "|~");
        t("(?:)*x", "", "x", "x");
        t("(?:a?)*?b", "", "aab", "aab");
        t("(a?)*", "", "aa", "aa|a");
        t("(?:a|())*", "", "aa", "aa|~");
        t("(?:(?:a*)*)*b", "", "aab", "aab");
        t("(|a)+", "", "aa", "aa|a");
        t("(a*){3}", "", "aa", "aa|");
        t("(?:a*){2,}b", "", "aab", "aab");
        t("(?:){99999999999}", "", "", "");
        t("(?:^){5}a", "", "a", "a");
        t(r"(?:\b)+a", "", "a", "a");
        t("(a*)*?b", "", "aab", "aab|aa");
        t("(?:a*?)*b", "", "aab", "aab");
        t("(?:a|b*)*c", "", "abbac", "abbac");
    }

    #[test]
    fn huge_bounds() {
        t("a{99999999999}", "", "aaa", "NOMATCH");
        t("a{0,99999999999}", "", "aaa", "aaa");
        t("(?:a{2}){99999999999}", "", "aaaa", "NOMATCH");
        t("(?:a|b){3,99999999999}", "", "abab", "abab");
        t("(a){1,4294967295}", "", "aa", "aa|a");
        assert_eq!(e("a{99999999999,99999999998}", ""), "numbers out of order in {} quantifier");
    }

    #[test]
    fn backrefs() {
        t(r"(a)\1", "", "aa", "aa|a");
        t(r"\1(a)", "", "aa", "a|a");
        t(r"(a)|\1b", "", "b", "b|~");
        t(r"(?:(a)|b)\1", "", "b", "b|~");
        t(r"(a)\1", "i", "aA", "aA|a");
        t(r"(a*)b\1+", "", "baaaac", "b|");
        t(r"(a\1)", "", "aa", "a|a");
        t(r"(.)(.)\2\1", "", "xabbay", "abba|a|b");
        t(r"(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)\10", "", "abcdefghijj", "abcdefghijj|a|b|c|d|e|f|g|h|i|j");
        t(r"(ab)\1", "", "aba", "NOMATCH");
        t(r"(é)\1", "i", "éÉ", "éÉ|é");
        t(r"(\w+) \1", "", "hello hello", "hello hello|hello");
        t(r"(?:(a)|b)*\1", "", "ab", "ab|~");
    }

    #[test]
    fn named_groups() {
        t(r"(?<x>a)\k<x>", "", "aa", "aa|a");
        t(r"\k<x>(?<x>a)", "", "a", "a|a");
        t(r"(?<a>.)(?<b>.)\k<b>\k<a>", "", "abba", "abba|a|b");
        t(r"(?<year>\d{4})-(?<month>\d{2})", "u", "on 2024-05", "2024-05|2024|05");
        t(r"(?<$_a1>x)", "", "x", "x|x");
        t(r"(?<ab>x)\k<ab>", "", "xx", "xx|x");
        t(r"\k", "", "k", "k");
        t(r"\k<a>", "", "k<a>", "k<a>");
        let r = re("(?<first>a)(b)(?<second>c)", "");
        assert_eq!(r.group_names(), &[(u("first"), 1), (u("second"), 3)]);
        assert_eq!(r.group_count(), 3);
        assert_eq!(e(r"(?<a>x)\k", ""), "Invalid named reference");
        assert_eq!(e(r"(?<a>x)\k<b>", ""), "Invalid named capture referenced");
        assert_eq!(e("(?<a>x)(?<a>y)", ""), "Duplicate capture group name");
        assert_eq!(e("(?<1a>x)", ""), "Invalid capture group name");
        assert_eq!(e("(?<>x)", ""), "Invalid capture group name");
        assert_eq!(e("(?<a", ""), "Invalid capture group name");
        assert_eq!(e(r"\k<a>", "u"), "Invalid named capture referenced");
    }

    #[test]
    fn lookahead() {
        assert_eq!(span("a(?=b)", "", &u("acab")), Some((2, 3)));
        assert_eq!(span("a(?!b)", "", &u("abac")), Some((2, 3)));
        t("(?=(a+))", "", "baaabac", "|aaa");
        t(r"(?=(a+))a*b\1", "", "baaabac", "aba|a");
        t(r"(.*?)a(?!(a+)b\2c)\2(.*)", "", "baaabaac", "baaabaac|ba|~|abaac");
        t("(?!(a)b)a", "", "ac", "a|~");
        t("(?=(a))(?!(b))a", "", "a", "a|a|~");
        t("(?=a|(b))b", "", "ab", "b|b");
        t(r"^(?=.*\d)(?=.*[a-z]).{4,}$", "", "ab1c", "ab1c");
        t(r"^(?=.*\d)(?=.*[a-z]).{4,}$", "", "abcd", "NOMATCH");
        // Lookaheads are atomic: no backtracking into them.
        t(r"(?=(a+))a\1", "", "aaa", "NOMATCH");
        t("(?=(a|ab))ab", "", "ab", "ab|a");
        t("a(?!)", "", "a", "NOMATCH");
        t("a(?=)", "", "a", "a");
    }

    #[test]
    fn lookbehind() {
        assert_eq!(span("(?<=a)b", "", &u("bab")), Some((2, 3)));
        assert_eq!(span("(?<!a)b", "", &u("abb")), Some((2, 3)));
        assert_eq!(span("(?<!abc)d", "", &u("abcd d")), Some((5, 6)));
        t(r"(?<=(\d+)(\d+))$", "", "1053", "|1|053");
        t(r"(?<=\1(a))b", "", "aab", "b|a");
        t(r"(?<=(a)\1)b", "", "aab", "b|a");
        t("(?<=([abc])+)d", "", "abcd", "d|a");
        t(r"(?<=\b)a", "", "a", "a");
        t("(?<=^(a+))b", "m", "aaab", "b|aaa");
        t(r"(?<=(\w)+)x", "", "abx", "x|a");
        t("(?<=a.c)d", "", "abcd", "d");
        t("(?<=a(?=b))b", "", "ab", "b");
        t(r"(?<=\$)\d+(?:\.\d+)?", "", "cost $10.50", "10.50");
        t(r"(?<!\$)\b\d+", "", "$10 20", "20");
        t("(?<=ab|c)d", "", "xcd", "d");
        t("(?<=a{2})b", "", "ab aab", "b");
        t("(?<=(?<x>a))b", "", "ab", "b|a");
        t("(?<=(?<!c)a)b", "", "cab ab", "b");
        t("(?<=(a|ab))c", "", "abc", "c|ab");
        t("(?<=a*?)b", "", "aab", "b");
        t("(?<!(a))b", "", "cb", "b|~");
    }

    #[test]
    fn anchors_and_boundaries() {
        t("^b", "m", "a\nb", "b");
        t("^b", "", "a\nb", "NOMATCH");
        t("a$", "m", "a\nb", "a");
        t("a$", "", "a\nb", "NOMATCH");
        t("^b", "m", "a\u{2028}b", "b");
        t("^b", "m", "a\u{2029}b", "b");
        t("a$", "m", "a\rb", "a");
        t("^$", "", "", "");
        t("^$", "m", "a\n\nb", "");
        t("^a|^b", "", "b", "b");
        t(r"\bfoo\b", "", "a foo b", "foo");
        t(r"\bfoo\b", "", "afoo b", "NOMATCH");
        t(r"\Boo", "", "foo", "oo");
        t(r"\b", "", "", "NOMATCH");
        t(r"\B", "", "", "");
        assert_eq!(span(r"\b", "", &u("  ab")), Some((2, 2)));
        assert_eq!(span("$", "", &u("abc")), Some((3, 3)));
        assert_eq!(span("^", "m", &u("abc")), Some((0, 0)));
    }

    #[test]
    fn dot_and_classes() {
        t(".", "", "\n", "NOMATCH");
        t(".", "s", "\n", "\n");
        t(".+", "", "ab\ncd", "ab");
        t(".", "", "\u{2029}", "NOMATCH");
        t(".", "", "\r", "NOMATCH");
        t("[abc]+", "", "xbcay", "bca");
        t("[^abc]+", "", "abxyc", "xy");
        t("[a-c]+", "", "abcd", "abc");
        t("[a-]+", "", "a-", "a-");
        t("[-a]+", "", "-a", "-a");
        t(r"[\b]", "", "\u{8}", "\u{8}");
        t("[]", "", "a", "NOMATCH");
        t("[^]", "", "\n", "\n");
        t(r"[\]]", "", "]", "]");
        t(r"[\-]", "u", "-", "-");
        t(r"[a\-z]+", "", "a-zb", "a-z");
        t("[.]", "", "a.", ".");
        t("[(]", "", "(", "(");
        t("[[]", "", "[", "[");
        t(r"\d+", "", "ab123", "123");
        t(r"\D+", "", "12ab3", "ab");
        t(r"\w+", "", "  foo_1 ", "foo_1");
        t(r"\W+", "", "a .b", " .");
        t(r"\s+", "", "a \t\n\u{a0}\u{feff}\u{2003}\u{3000}b", " \t\n\u{a0}\u{feff}\u{2003}\u{3000}");
        t(r"\s", "", "\u{200b}\u{180e}", "NOMATCH");
        t(r"\s+", "", "\u{1680}\u{2028}\u{202f}\u{205f}", "\u{1680}\u{2028}\u{202f}\u{205f}");
        t(r"\S+", "", " ab ", "ab");
        t(r"[\s\S]+", "", "a\nb", "a\nb");
        t(r"[\d\s]+", "", "a1 2b", "1 2");
        t(r"[^\d\s]+", "", "1 ab 2", "ab");
        t(r"[\D]+", "", "12ab3", "ab");
        t(r"[\W\d]+", "", "ab1 2c", "1 2");
    }

    #[test]
    fn escapes() {
        t(r"\t\n\v\f\r", "", "\t\n\u{b}\u{c}\r", "\t\n\u{b}\u{c}\r");
        t(r"\0", "", "\0", "\0");
        t(r"\cJ", "", "\n", "\n");
        t(r"\cj", "", "\n", "\n");
        t(r"\x41", "", "A", "A");
        t(r"A", "", "A", "A");
        t(r"\u{1F600}", "u", "😀", "😀");
        t(r"😀", "u", "😀", "😀");
        t(r"😀", "", "😀", "😀");
        t(r"\.", "", "a.", ".");
        t(r"\/", "", "/", "/");
        t(r"\$\^\*\+\?\(\)\[\]\{\}\|\\", "u", "$^*+?()[]{}|\\", "$^*+?()[]{}|\\");
        t(r"[\x41-\x43]+", "", "ABCD", "ABC");
        t(r"[A-\u{43}]+", "u", "ABCD", "ABC");
        t(r"[\0]", "u", "\0", "\0");
    }

    #[test]
    fn unicode_mode() {
        t(".", "u", "😀", "😀");
        t("^.$", "u", "😀", "😀");
        t("^.$", "", "😀", "NOMATCH");
        t("^..$", "", "😀", "😀");
        t("[😀]", "u", "😀", "😀");
        t("[^a]", "u", "😀", "😀");
        t("😀+", "u", "😀😀", "😀😀");
        t("[\u{1F600}-\u{1F64F}]+", "u", "😀😁", "😀😁");
        t(".{2}", "u", "😀😀", "😀😀");
        t("(?<=😀)a", "u", "😀a", "a");
        t("(?<=^.)a", "u", "😀a", "a");
        t("(?<=^.)a", "", "😀a", "NOMATCH");
        t(r"\u{1F600}*x", "u", "😀😀x", "😀😀x");
        t(".*a", "u", "😀😀a😀", "😀😀a");
        t("(?<=.*)b", "u", "😀b", "b");
        t(r"^[^x]*😀$", "u", "😀😀", "😀😀");
        t(r"^\S+$", "u", "a😀b", "a😀b");
        t(r"\u{61}", "u", "a", "a");
        assert_eq!(span(".", "", &u("😀")), Some((0, 1)));
        assert_eq!(span(".", "u", &u("😀")), Some((0, 2)));
        // Lone surrogates are their own characters; halves of a pair are not.
        let pair = [0xD83D, 0xDE00];
        assert_eq!(span(r"\ud83d", "u", &pair), None);
        assert_eq!(span(r"\ud83d", "", &pair), Some((0, 1)));
        assert_eq!(span(r"\ude00", "u", &pair), None);
        assert_eq!(span(r"\ude00", "", &pair), Some((1, 2)));
        assert_eq!(span(r"\ud83d", "u", &[0xD83D]), Some((0, 1)));
        assert_eq!(span(r"[\ud83d]", "u", &[0xD83D, 0x61]), Some((0, 1)));
        assert_eq!(span(r"[^\ud83d]", "u", &pair), Some((0, 2)));
        assert_eq!(span(".", "u", &[0xDE00, 0xD83D]), Some((0, 1)));
        assert_eq!(span("..", "u", &[0xDE00, 0xD83D]), Some((0, 2)));
        // A backreference must not match half of a surrogate pair.
        let inp = [0xD83D, 0x78, 0xD83D, 0xDE00];
        assert_eq!(span(r"(.)x\1", "u", &inp), None);
        assert_eq!(span(r"(.)x\1", "", &inp), Some((0, 3)));
        // Greedy single-character loops give back whole code points.
        assert_eq!(span(r".*\ude00", "u", &[0x61, 0xD83D, 0xDE00]), None);
        assert_eq!(span(r".*\ude00", "", &[0x61, 0xD83D, 0xDE00]), Some((0, 3)));
        assert_eq!(span(r"(?<=\ud83d.*)b", "u", &[0xD83D, 0xDE00, 0x62]), None);
    }

    #[test]
    fn unicode_properties() {
        t(r"\p{L}+", "u", "héllo1", "héllo");
        t(r"\p{Letter}+", "u", "1abc", "abc");
        t(r"\p{Lu}", "u", "aBc", "B");
        t(r"\p{Ll}+", "u", "ABcdE", "cd");
        t(r"\P{L}+", "u", "ab12c", "12");
        t(r"\p{Nd}+", "u", "a\u{663}4b", "\u{663}4");
        t(r"\p{N}+", "u", "a5\u{2167}b", "5\u{2167}");
        t(r"\p{Script=Greek}+", "u", "abγδ", "γδ");
        t(r"\p{sc=Han}", "u", "a漢", "漢");
        t(r"\p{Script=Cyrillic}+", "u", "abжд", "жд");
        t(r"\p{Script=Hiragana}+", "u", "aひらカ", "ひら");
        t(r"\p{Script=Katakana}+", "u", "ひカタ", "カタ");
        t(r"\p{Script=Latin}+", "u", "γabé1", "abé");
        t(r"\p{scx=Latin}", "u", "1a", "a");
        t(r"[\p{Ll}\d]+", "u", "Ab1c", "b1c");
        t(r"[^\p{L}]+", "u", "ab12c", "12");
        t(r"[\P{L}]+", "u", "ab12c", "12");
        t(r"\p{General_Category=Lu}", "u", "aB", "B");
        t(r"\p{gc=N}", "u", "a5", "5");
        t(r"\p{Any}", "u", "\n", "\n");
        t(r"\p{ASCII}+", "u", "é abc", " abc");
        t(r"\p{ASCII_Hex_Digit}+", "u", "xyzBEEF", "BEEF");
        t(r"\p{White_Space}", "u", "a b", " ");
        t(r"\p{Alphabetic}+", "u", "1ab2", "ab");
        t(r"\p{Uppercase}+", "u", "abCDe", "CD");
        t(r"\p{Lowercase}+", "u", "ABcdE", "cd");
        t(r"\p{P}", "u", "a!", "!");
        t(r"\p{Punctuation}+", "u", "a?!$", "?!");
        t(r"[\p{P}\p{S}]+", "u", "a$+€😀!b", "$+€😀!");
        t(r"\p{Sc}", "u", "a€", "€");
        t(r"[\p{IDS}][\p{IDC}]*", "u", "$1aé_9-", "aé_9");
        t(r"^\p{Cased}$", "u", "A", "A");
        t(r"\P{M}\p{M}*", "u", "e\u{301}x", "e\u{301}");
        t(r"\p{Emoji}\p{EMod}", "u", "a👋🏽", "👋🏽");
        t(r"\p{RI}{2}", "u", "x🇸🇪", "🇸🇪");
        t(r"\p{Zs}\p{Cc}", "u", "a \n", " \n");
        t(r"\p{L}", "u", "😀", "NOMATCH");
        t(r"\p{L}", "", "p{L}", "p{L}");
        assert_eq!(e(r"\p{Foo}", "u"), "Invalid property name");
        t(r"\p{Script=Hebrew}+", "u", "abשלוםcd", "שלום");
        t(r"\p{sc=Arab}", "u", "xمy", "م");
        t(r"\P{Script=Hangul}+", "u", "한x국", "x");
        // GitHub's right-to-left test.
        t(r"[\p{Script=Arabic}\p{Script=Syriac}\p{Script=Thaana}\p{Script=Mandaic}]", "u", "a\u{840}", "\u{840}");
        t(r"\p{Script=Adlam}", "u", "a\u{1E900}", "\u{1E900}");
        assert_eq!(e(r"\p{Script=Nope}", "u"), "Invalid property name");
        assert_eq!(e(r"\p{L", "u"), "Invalid property name");
        assert_eq!(e(r"\p", "u"), "Invalid property name");
        assert_eq!(e(r"\p{Script=Klingon}", "u"), "Invalid property name");
        assert_eq!(e(r"\p{foo=L}", "u"), "Invalid property name");
    }

    /// Every property name and value of ECMA-262 tables 67-69 (Unicode 15)
    /// compiles: an unknown one is an early error that sinks the whole script.
    #[test]
    fn unicode_property_names() {
        // The audit's failing inputs.
        for p in [r"\p{Diacritic}", r"[\p{L}\p{Nl}$_]", r"\p{Z}", r"\p{C}", r"\p{Cf}", r"\p{Script=Common}"] {
            re(p, "u");
            re(p, "v");
        }
        let gc = "L Letter LC Cased_Letter Lu Uppercase_Letter Ll Lowercase_Letter Lt Titlecase_Letter Lm Modifier_Letter \
                  Lo Other_Letter M Mark Combining_Mark Mn Nonspacing_Mark Mc Spacing_Mark Me Enclosing_Mark N Number \
                  Nd Decimal_Number digit Nl Letter_Number No Other_Number P Punctuation punct Pc Connector_Punctuation \
                  Pd Dash_Punctuation Ps Open_Punctuation Pe Close_Punctuation Pi Initial_Punctuation Pf Final_Punctuation \
                  Po Other_Punctuation S Symbol Sm Math_Symbol Sc Currency_Symbol Sk Modifier_Symbol So Other_Symbol \
                  Z Separator Zs Space_Separator Zl Line_Separator Zp Paragraph_Separator C Other Cc Control cntrl \
                  Cf Format Cs Surrogate Co Private_Use Cn Unassigned";
        for v in gc.split_whitespace() {
            re(&format!(r"\p{{{v}}}"), "u");
            re(&format!(r"\P{{gc={v}}}"), "u");
            re(&format!(r"\p{{General_Category={v}}}"), "u");
        }
        let binary = "ASCII ASCII_Hex_Digit AHex Alphabetic Alpha Any Assigned Bidi_Control Bidi_C Bidi_Mirrored Bidi_M \
                      Case_Ignorable CI Cased Changes_When_Casefolded CWCF Changes_When_Casemapped CWCM \
                      Changes_When_Lowercased CWL Changes_When_NFKC_Casefolded CWKCF Changes_When_Titlecased CWT \
                      Changes_When_Uppercased CWU Dash Default_Ignorable_Code_Point DI Deprecated Dep Diacritic Dia \
                      Emoji Emoji_Component EComp Emoji_Modifier EMod Emoji_Modifier_Base EBase Emoji_Presentation EPres \
                      Extended_Pictographic ExtPict Extender Ext Grapheme_Base Gr_Base Grapheme_Extend Gr_Ext Hex_Digit Hex \
                      IDS_Binary_Operator IDSB IDS_Trinary_Operator IDST ID_Continue IDC ID_Start IDS Ideographic Ideo \
                      Join_Control Join_C Logical_Order_Exception LOE Lowercase Lower Math Noncharacter_Code_Point NChar \
                      Pattern_Syntax Pat_Syn Pattern_White_Space Pat_WS Quotation_Mark QMark Radical Regional_Indicator RI \
                      Sentence_Terminal STerm Soft_Dotted SD Terminal_Punctuation Term Unified_Ideograph UIdeo Uppercase \
                      Upper Variation_Selector VS White_Space space XID_Continue XIDC XID_Start XIDS";
        for v in binary.split_whitespace() {
            re(&format!(r"\p{{{v}}}"), "u");
        }
        let scripts = "Adlam Adlm Ahom Anatolian_Hieroglyphs Hluw Arabic Arab Armenian Armn Avestan Avst Balinese Bali \
                       Bamum Bamu Bassa_Vah Bass Batak Batk Bengali Beng Bhaiksuki Bhks Bopomofo Bopo Brahmi Brah Braille \
                       Brai Buginese Bugi Buhid Buhd Canadian_Aboriginal Cans Carian Cari Caucasian_Albanian Aghb Chakma \
                       Cakm Cham Cherokee Cher Chorasmian Chrs Common Zyyy Coptic Copt Qaac Cuneiform Xsux Cypriot Cprt \
                       Cypro_Minoan Cpmn Cyrillic Cyrl Deseret Dsrt Devanagari Deva Dives_Akuru Diak Dogra Dogr Duployan \
                       Dupl Egyptian_Hieroglyphs Egyp Elbasan Elba Elymaic Elym Ethiopic Ethi Georgian Geor Glagolitic \
                       Glag Gothic Goth Grantha Gran Greek Grek Gujarati Gujr Gunjala_Gondi Gong Gurmukhi Guru Han Hani \
                       Hangul Hang Hanifi_Rohingya Rohg Hanunoo Hano Hatran Hatr Hebrew Hebr Hiragana Hira \
                       Imperial_Aramaic Armi Inherited Zinh Qaai Inscriptional_Pahlavi Phli Inscriptional_Parthian Prti \
                       Javanese Java Kaithi Kthi Kannada Knda Katakana Kana Kawi Kayah_Li Kali Kharoshthi Khar \
                       Khitan_Small_Script Kits Khmer Khmr Khojki Khoj Khudawadi Sind Lao Laoo Latin Latn Lepcha Lepc \
                       Limbu Limb Linear_A Lina Linear_B Linb Lisu Lycian Lyci Lydian Lydi Mahajani Mahj Makasar Maka \
                       Malayalam Mlym Mandaic Mand Manichaean Mani Marchen Marc Masaram_Gondi Gonm Medefaidrin Medf \
                       Meetei_Mayek Mtei Mende_Kikakui Mend Meroitic_Cursive Merc Meroitic_Hieroglyphs Mero Miao Plrd \
                       Modi Mongolian Mong Mro Mroo Multani Mult Myanmar Mymr Nabataean Nbat Nag_Mundari Nagm \
                       Nandinagari Nand New_Tai_Lue Talu Newa Nko Nkoo Nushu Nshu Nyiakeng_Puachue_Hmong Hmnp Ogham Ogam \
                       Ol_Chiki Olck Old_Hungarian Hung Old_Italic Ital Old_North_Arabian Narb Old_Permic Perm \
                       Old_Persian Xpeo Old_Sogdian Sogo Old_South_Arabian Sarb Old_Turkic Orkh Old_Uyghur Ougr Oriya \
                       Orya Osage Osge Osmanya Osma Pahawh_Hmong Hmng Palmyrene Palm Pau_Cin_Hau Pauc Phags_Pa Phag \
                       Phoenician Phnx Psalter_Pahlavi Phlp Rejang Rjng Runic Runr Samaritan Samr Saurashtra Saur \
                       Sharada Shrd Shavian Shaw Siddham Sidd SignWriting Sgnw Sinhala Sinh Sogdian Sogd Sora_Sompeng \
                       Sora Soyombo Soyo Sundanese Sund Syloti_Nagri Sylo Syriac Syrc Tagalog Tglg Tagbanwa Tagb Tai_Le \
                       Tale Tai_Tham Lana Tai_Viet Tavt Takri Takr Tamil Taml Tangsa Tnsa Tangut Tang Telugu Telu Thaana \
                       Thaa Thai Tibetan Tibt Tifinagh Tfng Tirhuta Tirh Toto Ugaritic Ugar Unknown Zzzz Vai Vaii \
                       Vithkuqi Vith Wancho Wcho Warang_Citi Wara Yezidi Yezi Yi Yiii Zanabazar_Square Zanb";
        for v in scripts.split_whitespace() {
            re(&format!(r"\p{{Script={v}}}"), "u");
            re(&format!(r"\p{{sc={v}}}"), "u");
            re(&format!(r"\P{{scx={v}}}"), "u");
            re(&format!(r"\p{{Script_Extensions={v}}}"), "v");
        }
        // Script names are only values, binary names only lone names.
        assert_eq!(e(r"\p{Latin}", "u"), "Invalid property name");
        assert_eq!(e(r"\p{Script=L}", "u"), "Invalid property name");
        assert_eq!(e(r"\p{gc=Alphabetic}", "u"), "Invalid property name");
    }

    /// The property sets: General_Category is exact (UCD table), the rest
    /// right for the common characters.
    #[test]
    fn unicode_property_values() {
        // Range tables are sorted and disjoint (binary search), and the
        // script tables do not overlap (one Script per code point).
        for (name, r) in props::all_tables() {
            for w in r.windows(2) {
                assert!(w[0].0 <= w[0].1 && w[0].1 < w[1].0, "{name}: {:X?} {:X?}", w[0], w[1]);
            }
        }
        assert_eq!(props::script_overlaps(), vec![]);
        // General_Category.
        t(r"\p{Lt}", "u", "aD\u{1C5}", "\u{1C5}");
        t(r"\p{Lm}", "u", "a\u{2B0}", "\u{2B0}");
        t(r"\p{Lo}+", "u", "aאב1", "אב");
        t(r"\p{LC}+", "u", "1aB\u{1C5}!", "aB\u{1C5}");
        t(r"\p{Nl}", "u", "5\u{2167}", "\u{2167}");
        t(r"\p{No}", "u", "1½", "½");
        t(r"\p{Nd}", "u", "x\u{1D7CE}", "\u{1D7CE}");
        t(r"\p{Z}", "u", "a\u{2028}", "\u{2028}");
        t(r"\p{Zp}", "u", "a \u{2029}", "\u{2029}");
        t(r"\p{C}", "u", "a\u{200B}", "\u{200B}");
        t(r"\p{Cf}", "u", "a\u{AD}", "\u{AD}");
        t(r"\p{Co}", "u", "a\u{E000}", "\u{E000}");
        t(r"\p{Cn}", "u", "a\u{378}", "\u{378}");
        t(r"\p{Assigned}+", "u", "\u{378}ab", "ab");
        t(r"\p{Pd}", "u", "a(-", "-");
        t(r"\p{Ps}", "u", "a)(", "(");
        t(r"\p{Pi}", "u", "a»«", "«");
        t(r"\p{Sm}", "u", "a$+", "+");
        t(r"\p{Sk}", "u", "a+^", "^");
        t(r"\p{So}", "u", "a$©", "©");
        t(r"\p{Mn}", "u", "e\u{301}", "\u{301}");
        t(r"\p{Mc}", "u", "\u{915}\u{903}", "\u{903}");
        t(r"\p{Me}", "u", "a\u{20DD}", "\u{20DD}");
        // Beyond the blocks the old approximate tables had.
        t(r"\p{P}", "u", "a\u{55D}", "\u{55D}");
        t(r"\p{M}", "u", "a\u{11001}", "\u{11001}");
        t(r"\p{S}", "u", "a\u{1F600}", "\u{1F600}");
        t(r"\p{L}+", "u", "1\u{10D00}\u{1E900}", "\u{10D00}\u{1E900}");
        // gc=Lu is not the Uppercase property.
        t(r"\p{Lu}", "u", "Ⓐ", "NOMATCH");
        t(r"\p{Uppercase}", "u", "aⒶ", "Ⓐ");
        t(r"[\p{L}\p{Nl}$_]+", "u", "-a\u{2167}$_-", "a\u{2167}$_");
        // Scripts.
        t(r"\p{Script=Common}+", "u", "a1 !b", "1 !");
        t(r"\p{sc=Zyyy}", "u", "aー", "ー");
        t(r"\p{sc=Inherited}", "u", "e\u{301}", "\u{301}");
        t(r"\p{sc=Zinh}", "u", "a\u{200D}", "\u{200D}");
        t(r"\p{sc=Unknown}", "u", "a\u{378}", "\u{378}");
        t(r"\p{sc=Hira}+", "u", "aひらー、", "ひら");
        t(r"\p{scx=Hira}+", "u", "aひらー、", "ひらー、");
        t(r"\p{scx=Hani}+", "u", "a漢、", "漢、");
        t(r"\p{scx=Common}", "u", "、x1", "1");
        t(r"\p{sc=Grek}", "u", "\u{37E}", "NOMATCH");
        t(r"\p{sc=Latn}", "u", "\u{1D400}", "NOMATCH");
        t(r"\p{sc=Han}+", "u", "a漢字\u{20000}", "漢字\u{20000}");
        t(r"\p{sc=Olck}", "u", "a\u{1C5A}", "\u{1C5A}");
        t(r"\p{Script=Oriya}", "u", "a\u{B15}", "\u{B15}");
        t(r"\P{sc=Cyrl}+", "u", "жabж", "ab");
        // Binary properties.
        t(r"\p{Diacritic}", "u", "e\u{301}", "\u{301}");
        t(r"\p{Hex}+", "u", "xf\u{FF46}", "f\u{FF46}");
        t(r"\p{Dash}", "u", "a\u{2014}", "\u{2014}");
        t(r"\p{QMark}", "u", "a„", "„");
        t(r"\p{Ideo}", "u", "a〇", "〇");
        t(r"\p{UIdeo}", "u", "〇", "NOMATCH");
        t(r"\p{UIdeo}", "u", "a漢", "漢");
        t(r"\p{Math}", "u", "a∑", "∑");
        t(r"\p{Math}", "u", "a\u{1D400}", "\u{1D400}");
        t(r"\p{Gr_Ext}", "u", "e\u{301}", "\u{301}");
        t(r"\p{Gr_Base}+", "u", "e\u{301}", "e");
        t(r"\p{CWL}", "u", "aB", "B");
        t(r"\p{CWU}", "u", "Ab", "b");
        t(r"\p{CWT}", "u", "\u{1C5}\u{1C4}", "\u{1C4}");
        t(r"\p{CWCF}", "u", "aß", "ß");
        t(r"\p{CWKCF}", "u", "a\u{FB01}", "\u{FB01}");
        t(r"\p{CI}", "u", "a'", "'");
        t(r"\p{NChar}", "u", "a\u{FDD0}", "\u{FDD0}");
        t(r"\p{Bidi_M}", "u", "a(", "(");
        t(r"\p{Term}", "u", "a.", ".");
        t(r"\p{STerm}", "u", "a,?", "?");
        t(r"\p{VS}", "u", "a\u{FE0F}", "\u{FE0F}");
        t(r"\p{DI}", "u", "a\u{AD}", "\u{AD}");
        t(r"\p{SD}", "u", "ai", "i");
        t(r"\p{Join_C}", "u", "a\u{200D}", "\u{200D}");
        t(r"\p{EPres}", "u", "a#\u{1F600}", "\u{1F600}");
        t(r"\p{ExtPict}", "u", "a\u{1F3FB}\u{2764}", "\u{2764}");
        t(r"\p{ExtPict}", "u", "a\u{1F600}", "\u{1F600}");
    }

    #[test]
    fn ignore_case() {
        t("abc", "i", "ABC", "ABC");
        t("ABC", "i", "abc", "abc");
        t("[a-z]+", "i", "ABC", "ABC");
        t("[A-Z]+", "i", "abc", "abc");
        t("[^a]", "i", "A", "NOMATCH");
        t("[^A]", "i", "a", "NOMATCH");
        t(r"ſ", "i", "s", "NOMATCH");
        t(r"ſ", "iu", "s", "s");
        t(r"ſ", "iu", "S", "S");
        t("s", "iu", "\u{17f}", "\u{17f}");
        t("[a-z]", "iu", "\u{17f}", "\u{17f}");
        t("[a-z]", "i", "\u{17f}", "NOMATCH");
        t(r"K", "iu", "k", "k");
        t("k", "iu", "\u{212a}", "\u{212a}");
        t("[k]", "iu", "\u{212a}", "\u{212a}");
        t(r"[K]", "iu", "K", "K");
        t(r"K", "i", "k", "NOMATCH");
        t(r"\w", "iu", "\u{17f}", "\u{17f}");
        t(r"\w", "i", "\u{17f}", "NOMATCH");
        t(r"[\W]", "iu", "s", "NOMATCH");
        t(r"\b", "iu", "\u{17f}", "");
        t("é", "i", "É", "É");
        t("[à-ÿ]", "i", "É", "É");
        t("ß", "i", "SS", "NOMATCH");
        t("ß", "iu", "\u{1e9e}", "\u{1e9e}");
        t("σ", "i", "ς", "ς");
        t("[ς]", "i", "σ", "σ");
        t("[ς]", "iu", "Σ", "Σ");
        t("ǆ", "i", "ǅ", "ǅ");
        t("[ǅ]", "i", "ǆ", "ǆ");
        t("i", "i", "İ", "NOMATCH");
        t("I", "i", "ı", "NOMATCH");
        t("ı", "iu", "i", "NOMATCH");
        t("[µ]", "i", "μ", "μ");
        t("жд", "i", "ЖД", "ЖД");
        t(r"\u{10400}", "iu", "\u{10428}", "\u{10428}");
        t(r"[\u{10428}]", "iu", "\u{10400}", "\u{10400}");
        t(r"\p{Lu}", "iu", "a", "a");
        t("a.c", "is", "A\nC", "A\nC");
    }

    #[test]
    fn annex_b() {
        t(r"\c", "", "\\c", "\\c");
        t(r"\c1", "", "\\c1", "\\c1");
        t("a{", "", "a{", "a{");
        t("a{1", "", "a{1", "a{1");
        t("a{1,", "", "a{1,", "a{1,");
        t("a{,2}", "", "a{,2}", "a{,2}");
        t("{", "", "{", "{");
        t("}", "", "}", "}");
        t("]", "", "]", "]");
        t("x{a}", "", "x{a}", "x{a}");
        t(r"\1", "", "\u{1}", "\u{1}");
        t(r"\101", "", "A", "A");
        t(r"\8", "", "8", "8");
        t(r"\9", "", "9", "9");
        t(r"\x4", "", "x4", "x4");
        t(r"\u00", "", "u00", "u00");
        t(r"\u{2}", "", "uu", "uu");
        t("(?=a)*a", "", "a", "a");
        t("(?=a)+a", "", "a", "a");
        t("(?!a){2}b", "", "b", "b");
        t("(?=(a))?a", "", "a", "a|~");
        t(r"\a", "", "a", "a");
        t(r"\-", "", "-", "-");
        t(r"\_", "", "_", "_");
        t(r"[\c_]", "", "\u{1f}", "\u{1f}");
        t(r"[\c]", "", "c", "c");
        t(r"[\c]", "", "\\", "\\");
        t(r"[\d-x]+", "", "1-x", "1-x");
        t(r"[a-\d]+", "", "a-1", "a-1");
        t(r"\400", "", "\u{20}0", "\u{20}0");
        t(r"\08", "", "\u{0}8", "\u{0}8");
        t(r"\012", "", "\n", "\n");
        t(r"(a)\2", "", "a\u{2}", "a\u{2}|a");
        t(r"[\1]", "", "\u{1}", "\u{1}");
        t(r"[\8]", "", "8", "8");
        t(r"[\k]", "", "k", "k");
    }

    #[test]
    fn syntax_errors() {
        assert_eq!(e("*a", ""), "Nothing to repeat");
        assert_eq!(e("a**", ""), "Nothing to repeat");
        assert_eq!(e("+", ""), "Nothing to repeat");
        assert_eq!(e("?", ""), "Nothing to repeat");
        assert_eq!(e("a|*", ""), "Nothing to repeat");
        assert_eq!(e("(*)", ""), "Nothing to repeat");
        assert_eq!(e("^*", ""), "Nothing to repeat");
        assert_eq!(e("$+", ""), "Nothing to repeat");
        assert_eq!(e(r"\b+", ""), "Nothing to repeat");
        assert_eq!(e("(?<=a)*", ""), "Nothing to repeat");
        assert_eq!(e("a{1}{2}", ""), "Nothing to repeat");
        assert_eq!(e("{1}", ""), "Nothing to repeat");
        assert_eq!(e("a{2,1}", ""), "numbers out of order in {} quantifier");
        assert_eq!(e("[b-a]", ""), "Range out of order in character class");
        assert_eq!(e("(", ""), "Unterminated group");
        assert_eq!(e("(a", ""), "Unterminated group");
        assert_eq!(e("(?:a", ""), "Unterminated group");
        assert_eq!(e(")", ""), "Unmatched ')'");
        assert_eq!(e("a)", ""), "Unmatched ')'");
        assert_eq!(e("[a", ""), "Unterminated character class");
        assert_eq!(e("[a-", ""), "Unterminated character class");
        assert_eq!(e("\\", ""), "\\ at end of pattern");
        assert_eq!(e("[\\", ""), "\\ at end of pattern");
        assert_eq!(e("(?", ""), "Invalid group");
        assert_eq!(e("(?x)", ""), "Invalid group");
        // Unicode mode is strict.
        assert_eq!(e(r"\a", "u"), "Invalid escape");
        assert_eq!(e("{", "u"), "Nothing to repeat");
        assert_eq!(e("}", "u"), "Lone quantifier brackets");
        assert_eq!(e("]", "u"), "Lone quantifier brackets");
        assert_eq!(e("a{", "u"), "Incomplete quantifier");
        assert_eq!(e("a{1,", "u"), "Incomplete quantifier");
        assert_eq!(e(r"\c", "u"), "Invalid unicode escape");
        assert_eq!(e(r"\1", "u"), "Invalid escape");
        assert_eq!(e(r"\x4", "u"), "Invalid escape");
        assert_eq!(e(r"\u00", "u"), "Invalid Unicode escape");
        assert_eq!(e(r"\u{110000}", "u"), "Invalid Unicode escape");
        assert_eq!(e(r"\u{}", "u"), "Invalid Unicode escape");
        assert_eq!(e(r"[\d-x]", "u"), "Invalid character class");
        assert_eq!(e("(?=a)*", "u"), "Nothing to repeat");
        assert_eq!(e(r"\-", "u"), "Invalid escape");
        assert_eq!(e(r"\00", "u"), "Invalid decimal escape");
        assert_eq!(e(r"[\1]", "u"), "Invalid class escape");
        assert_eq!(e(r"\k", "u"), "Invalid named reference");
        assert_eq!(e(r"[\k]", "u"), "Invalid escape");
    }

    #[test]
    fn nesting_limit() {
        let deep = |n: usize| format!("{}a{}", "(".repeat(n), ")".repeat(n));
        let r = re(&deep(MAX_DEPTH), "");
        assert_eq!(r.group_count(), MAX_DEPTH);
        assert_eq!(r.find_from(&u("xa"), 0).unwrap().unwrap()[MAX_DEPTH], Some((1, 2)));
        assert_eq!(e(&deep(MAX_DEPTH + 1), ""), "Regular expression too large");
        assert_eq!(e(&deep(5000), ""), "Regular expression too large");
        let nested = format!("{}a{}", "(?:".repeat(200), ")*".repeat(200));
        t(&nested, "", "aaa", "aaa");
        let looks = format!("{}a{}", "(?=".repeat(100), ")".repeat(100));
        t(&looks, "", "a", "");
        assert_eq!(e(&"()".repeat(MAX_GROUPS + 1), ""), "Too many captures");
    }

    #[test]
    fn match_at_and_find_from() {
        let r = re("b", "");
        let inp = u("abab");
        assert_eq!(r.match_at(&inp, 0).unwrap(), None);
        assert_eq!(r.match_at(&inp, 1).unwrap(), Some(vec![Some((1, 2))]));
        assert_eq!(r.match_at(&inp, 4).unwrap(), None);
        assert_eq!(r.match_at(&inp, 5).unwrap(), None);
        assert_eq!(r.match_at(&inp, usize::MAX).unwrap(), None);
        assert_eq!(r.find_from(&inp, 2).unwrap(), Some(vec![Some((3, 4))]));
        assert_eq!(r.find_from(&inp, 4).unwrap(), None);
        assert_eq!(r.find_from(&inp, 99).unwrap(), None);
        assert_eq!(re("(?<=a)b", "").match_at(&inp, 1).unwrap(), Some(vec![Some((1, 2))]));
        assert_eq!(re("^b", "").match_at(&inp, 1).unwrap(), None);
        assert_eq!(re("^b", "").find_from(&inp, 1).unwrap(), None);
        assert_eq!(re("^b", "m").find_from(&u("a\nb"), 1).unwrap(), Some(vec![Some((2, 3))]));
        assert_eq!(re("", "").find_from(&inp, 4).unwrap(), Some(vec![Some((4, 4))]));
        assert_eq!(re("", "").match_at(&[], 0).unwrap(), Some(vec![Some((0, 0))]));
        // A global-style loop.
        let (r, inp) = (re("a(n)?", ""), u("banana"));
        let (mut from, mut spans) = (0, Vec::new());
        while let Some(c) = r.find_from(&inp, from).unwrap() {
            let (s, e) = c[0].unwrap();
            spans.push((s, e));
            from = if e == s { e + 1 } else { e };
        }
        assert_eq!(spans, [(1, 3), (3, 5), (5, 6)]);
        // Unicode scanning advances by code point.
        assert_eq!(re("", "u").find_from(&u("😀"), 1).unwrap(), Some(vec![Some((1, 1))]));
        assert_eq!(span("😀", "u", &u("a😀")), Some((1, 3)));
        assert_eq!(span("b+", "", &u("aaabbb")), Some((3, 6)));
    }

    #[test]
    fn step_limit() {
        let start = std::time::Instant::now();
        let inp = u("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa!");
        assert_eq!(re("^(a+)+$", "").find_from(&inp, 0), Err(MatchError::StepLimit));
        assert_eq!(re("(a+)+b", "").match_at(&inp, 0), Err(MatchError::StepLimit));
        assert_eq!(re("^(a|a)*$", "").match_at(&inp, 0), Err(MatchError::StepLimit));
        assert_eq!(re("^(?:a|a)*$", "").match_at(&inp, 0), Err(MatchError::StepLimit));
        assert_eq!(re("(?:a*)*$", "").match_at(&inp[..20], 0).unwrap(), Some(vec![Some((0, 20))]));
        // An empty body with captures and a huge minimum just runs out of budget.
        assert_eq!(re("(){4000000000}", "").match_at(&inp, 0), Err(MatchError::StepLimit));
        if !cfg!(debug_assertions) {
            // Unbounded backtracking on 36 'a's takes 2^36 steps (hours); allow headroom
            // for loaded CI VMs running tests in parallel (was 4s, hit 7.8s on GitHub Actions).
            assert!(start.elapsed().as_secs_f64() < 20.0, "{:?}", start.elapsed());
        }
    }

    /// An unanchored pattern led by a greedy single-character loop that
    /// fails over a long run is linear, not quadratic against the budget.
    #[test]
    fn leading_loop_skip() {
        let n = 100_000;
        let spaces: String = " ".repeat(n) + "x";
        let a: String = "a".repeat(n);
        assert_eq!(re(r"\s+$", "").find_from(&u(&spaces), 0), Ok(None));
        assert_eq!(re("a*b", "").find_from(&u(&a), 0), Ok(None));
        assert_eq!(re(r".*foo", "").find_from(&u(&a), 0), Ok(None));
        assert_eq!(re(r"[a-z0-9]+\.js", "i").find_from(&u(&a), 0), Ok(None));
        // Starts past the run are still tried, and matches are the same.
        t("a+b", "", "aaaxab", "ab");
        t("a{2,}b", "", "aaxaab", "aab");
        t(r"\s+$", "", "a  b  ", "  ");
        t(".*foo", "", "xx\nyfoo", "yfoo");
        t("[^x]*x(y)", "", "abxzabxy", "zabxy|y");
        t("a*b", "u", "\u{1F600}aab", "aab");
        t(".*b", "u", "\u{1F600}\u{1F600}c\nb", "b");
        t(r"\w*(?<=c)d", "", "abc-cd", "cd");
    }

    #[test]
    fn long_inputs() {
        let n = 1_000_000;
        let a = vec![b'a' as u16; n];
        assert_eq!(span("a*", "", &a), Some((0, n)));
        assert_eq!(span("a*?$", "", &a), Some((0, n)));
        assert_eq!(span("(a)*", "", &a), Some((0, n)));
        assert_eq!(span("(?:a|b)+", "", &a), Some((0, n)));
        assert_eq!(span("a+b", "", &a[..2000]), None);
        assert_eq!(re("a*b", "").match_at(&a, 0).unwrap(), None);
        assert_eq!(re("(?<=a*)$", "").match_at(&a, n).unwrap(), Some(vec![Some((n, n))]));
        assert_eq!(re("(?<=^(?:a)*)$", "").match_at(&a, n).unwrap(), Some(vec![Some((n, n))]));
        assert_eq!(span("[^b]*$", "u", &a), Some((0, n)));
        assert_eq!(span(r"^(?:\w\w)*$", "", &a), Some((0, n)));

        let ab = u(&"ab".repeat(250_000));
        assert_eq!(span("(?:ab)*", "", &ab), Some((0, 500_000)));
        assert_eq!(span("(ab)*?$", "", &ab), Some((0, 500_000)));
        assert_eq!(re("(?:ab)*c", "").match_at(&ab, 0).unwrap(), None);

        let mut y = vec![b'y' as u16; 200_000];
        assert_eq!(re(".*x", "").match_at(&y, 0).unwrap(), None);
        assert_eq!(span("^.*x", "", &y), None);
        assert_eq!(re("(.|\n)*x", "").match_at(&y, 0).unwrap(), None);
        y.push(b'x' as u16);
        assert_eq!(span(".*x", "", &y), Some((0, 200_001)));
        assert_eq!(span("(.|\n)*?x", "", &y), Some((0, 200_001)));
        assert_eq!(span("x", "", &y), Some((200_000, 200_001)));

        let emoji = u(&"😀".repeat(100_000));
        assert_eq!(span(".*", "u", &emoji), Some((0, 200_000)));
        assert_eq!(re(".*a", "u").match_at(&emoji, 0).unwrap(), None);
        // A backreference to a very long capture.
        let mut twice = a[..100_000].to_vec();
        twice.push(b'-' as u16);
        twice.extend_from_slice(&a[..100_000]);
        assert_eq!(span(r"^(a+)-\1$", "", &twice), Some((0, 200_001)));
    }
}
