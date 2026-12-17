//! The decoders and encoders of the Encoding Standard other than UTF-8 and
//! UTF-16: the single-byte ones, the legacy CJK ones (sections 10 to 14),
//! `replacement` and `x-user-defined`.
//!
//! Each decoder is the standard's handler, run one byte at a time with an
//! I/O queue into which it can restore bytes. Its whole state fits in four
//! bytes, so a streaming caller (`TextDecoder` with `{stream: true}`) can
//! keep it as a number between calls: [`Decoder::state`] and
//! [`Decoder::with_state`].
//!
//! The CJK indexes are compressed in the binary (`*.z`, from
//! `tools/gen_encoding_tables.py`) and inflated on first use; the reverse
//! maps the encoders need are built from them on first use too.

use super::{Encoding, SINGLE_BYTE, tables};
use std::sync::OnceLock;

// ---------------------------------------------------------------------------
// Indexes.

#[derive(Clone, Copy)]
pub(super) enum Index {
    Jis0208,
    Jis0212,
    EucKr,
    Gb18030,
    Big5,
}

static JIS0208_Z: &[u8] = include_bytes!("jis0208.z");
static JIS0212_Z: &[u8] = include_bytes!("jis0212.z");
static EUC_KR_Z: &[u8] = include_bytes!("euc_kr.z");
static GB18030_Z: &[u8] = include_bytes!("gb18030.z");
static BIG5_Z: &[u8] = include_bytes!("big5.z");

static TABLES: [OnceLock<Vec<u32>>; 5] = [const { OnceLock::new() }; 5];

/// Every code point of an index by pointer; 0 where the pointer has none.
fn table(index: Index) -> &'static [u32] {
    let (data, len) = match index {
        Index::Jis0208 => (JIS0208_Z, tables::JIS0208_LEN),
        Index::Jis0212 => (JIS0212_Z, tables::JIS0212_LEN),
        Index::EucKr => (EUC_KR_Z, tables::EUC_KR_LEN),
        Index::Gb18030 => (GB18030_Z, tables::GB18030_LEN),
        Index::Big5 => (BIG5_Z, tables::BIG5_LEN),
    };
    TABLES[index as usize].get_or_init(|| {
        // Three byte planes of 24-bit deltas from the last non-zero entry.
        let planes = slop_deflate::zlib_decompress(data).expect("encoding index");
        assert_eq!(planes.len(), len * 3);
        let mut out = Vec::with_capacity(len);
        let mut prev = 0u32;
        for i in 0..len {
            let delta = planes[i] as u32 | (planes[len + i] as u32) << 8 | (planes[2 * len + i] as u32) << 16;
            let v = prev.wrapping_add(delta) & 0xFF_FFFF;
            if v != 0 {
                prev = v;
            }
            out.push(v);
        }
        out
    })
}

/// "Index code point": the code point for `pointer` in `index`.
pub(super) fn code_point(index: Index, pointer: usize) -> Option<char> {
    table(index).get(pointer).copied().filter(|&c| c != 0).and_then(char::from_u32)
}

/// The reverse maps, sorted by code point: (code point, pointer).
#[derive(Clone, Copy)]
enum Reverse {
    /// Index jis0208, first pointer (EUC-JP, ISO-2022-JP).
    Jis0208,
    /// "Index Shift_JIS pointer": jis0208 without pointers 8272 to 8835.
    ShiftJis,
    EucKr,
    Gb18030,
    /// "Index Big5 pointer": no pointers below (0xA1 - 0x81) × 157, and the
    /// last pointer for six code points.
    Big5,
}

static REVERSE: [OnceLock<Vec<(u32, u16)>>; 5] = [const { OnceLock::new() }; 5];

fn pointer_of(which: Reverse, cp: char) -> Option<usize> {
    let map = REVERSE[which as usize].get_or_init(|| {
        let (index, skip): (Index, fn(usize) -> bool) = match which {
            Reverse::Jis0208 => (Index::Jis0208, |_| false),
            Reverse::ShiftJis => (Index::Jis0208, |p| (8272..=8835).contains(&p)),
            Reverse::EucKr => (Index::EucKr, |_| false),
            Reverse::Gb18030 => (Index::Gb18030, |_| false),
            Reverse::Big5 => (Index::Big5, |p| p < (0xA1 - 0x81) * 157),
        };
        let mut map: Vec<(u32, u16)> =
            table(index).iter().enumerate().filter(|&(p, &c)| c != 0 && !skip(p)).map(|(p, &c)| (c, p as u16)).collect();
        // Stable: equal code points keep their pointers in order.
        map.sort_by_key(|&(c, _)| c);
        let last = |c: u32| matches!(which, Reverse::Big5) && matches!(c, 0x2550 | 0x255E | 0x2561 | 0x256A | 0x5341 | 0x5345);
        let mut out: Vec<(u32, u16)> = Vec::with_capacity(map.len());
        for (c, p) in map {
            match out.last_mut() {
                Some(prev) if prev.0 == c => {
                    if last(c) {
                        prev.1 = p;
                    }
                }
                _ => out.push((c, p)),
            }
        }
        out
    });
    let cp = cp as u32;
    map.binary_search_by_key(&cp, |&(c, _)| c).ok().map(|i| map[i].1 as usize)
}

/// "Index gb18030 ranges code point".
fn gb18030_ranges_code_point(pointer: u32) -> Option<char> {
    if (pointer > 39419 && pointer < 189000) || pointer > 1237575 {
        return None;
    }
    if pointer == 7457 {
        return Some('\u{E7C7}');
    }
    if pointer >= 189000 {
        return char::from_u32(0x10000 + pointer - 189000);
    }
    let i = tables::GB18030_RANGES.partition_point(|&(p, _)| p <= pointer).checked_sub(1)?;
    let (offset, cp) = tables::GB18030_RANGES[i];
    char::from_u32(cp + pointer - offset)
}

/// "Index gb18030 ranges pointer".
fn gb18030_ranges_pointer(cp: char) -> u32 {
    let cp = cp as u32;
    if cp == 0xE7C7 {
        return 7457;
    }
    if cp >= 0x10000 {
        return 189000 + cp - 0x10000;
    }
    let i = tables::GB18030_RANGES.partition_point(|&(_, c)| c <= cp) - 1;
    let (pointer, offset) = tables::GB18030_RANGES[i];
    pointer + cp - offset
}

// ---------------------------------------------------------------------------
// Decoders.

/// What a handler returns for one byte (or the end of the queue).
enum Step {
    Continue,
    Finished,
    Error,
    One(char),
    Two(char, char),
}

// ISO-2022-JP decoder states.
const ASCII: u8 = 0;
const ROMAN: u8 = 1;
const KATAKANA: u8 = 2;
const LEAD: u8 = 3;
const TRAIL: u8 = 4;
const ESCAPE_START: u8 = 5;
const ESCAPE: u8 = 6;

/// A decoder for one of the encodings this module handles, mid-stream.
#[derive(Clone, Debug)]
pub struct Decoder {
    encoding: Encoding,
    /// The handler's state: the leading byte(s) and flags, by encoding.
    /// gb18030: first, second, third. EUC-JP: leading, jis0212 (d).
    /// ISO-2022-JP: leading (a), decoder state (b), output state (c),
    /// output flag (d). Shift_JIS, EUC-KR, Big5: leading. replacement:
    /// whether the error was returned (d).
    a: u8,
    b: u8,
    c: u8,
    d: u8,
}

impl Decoder {
    pub fn new(encoding: Encoding) -> Decoder {
        Decoder { encoding, a: 0, b: 0, c: 0, d: 0 }
    }

    /// A decoder in the state [`Decoder::state`] returned.
    pub fn with_state(encoding: Encoding, state: u32) -> Decoder {
        let [a, b, c, d] = state.to_le_bytes();
        Decoder { encoding, a, b, c, d }
    }

    pub fn state(&self) -> u32 {
        u32::from_le_bytes([self.a, self.b, self.c, self.d])
    }

    /// Decode `bytes`, appending to `out`; when `last`, the end of the
    /// stream follows them. Errors become U+FFFD, or with `fatal` stop the
    /// decoding with `Err`.
    pub fn decode(&mut self, bytes: &[u8], last: bool, fatal: bool, out: &mut String) -> Result<(), ()> {
        // Bytes the handler restored to the queue, the next one last.
        let mut restored: Vec<u8> = Vec::new();
        let mut i = 0;
        loop {
            let byte = if let Some(b) = restored.pop() {
                Some(b)
            } else if i < bytes.len() {
                i += 1;
                Some(bytes[i - 1])
            } else if last {
                None
            } else {
                return Ok(());
            };
            match self.handle(byte, &mut restored) {
                Step::Continue => {}
                Step::Finished => return Ok(()),
                Step::Error => {
                    if fatal {
                        *self = Decoder::new(self.encoding);
                        return Err(());
                    }
                    out.push('\u{FFFD}');
                }
                Step::One(c) => out.push(c),
                Step::Two(c, d) => {
                    out.push(c);
                    out.push(d);
                }
            }
        }
    }

    fn handle(&mut self, byte: Option<u8>, restore: &mut Vec<u8>) -> Step {
        // `restore` pops from the end: push in reverse order.
        fn back(restore: &mut Vec<u8>, bytes: &[u8]) {
            restore.extend(bytes.iter().rev());
        }
        let cp = |v: u32| char::from_u32(v).map_or(Step::Error, Step::One);
        match self.encoding {
            Encoding::SingleByte(i) => match byte {
                None => Step::Finished,
                Some(b) if b < 0x80 => Step::One(b as char),
                Some(b) => match SINGLE_BYTE[i as usize].table[(b - 0x80) as usize] {
                    0xFFFD => Step::Error,
                    c => cp(c as u32),
                },
            },
            Encoding::XUserDefined => match byte {
                None => Step::Finished,
                Some(b) if b < 0x80 => Step::One(b as char),
                Some(b) => cp(0xF780 + b as u32 - 0x80),
            },
            Encoding::Replacement => match byte {
                None => Step::Finished,
                Some(_) if self.d == 0 => {
                    self.d = 1;
                    Step::Error
                }
                Some(_) => Step::Finished,
            },
            Encoding::Gbk | Encoding::Gb18030 => self.gb18030(byte, restore, back),
            Encoding::Big5 => {
                let Some(b) = byte else {
                    if self.a != 0 {
                        self.a = 0;
                        return Step::Error;
                    }
                    return Step::Finished;
                };
                if self.a != 0 {
                    let leading = self.a;
                    self.a = 0;
                    let offset = if b < 0x7F { 0x40 } else { 0x62 };
                    if matches!(b, 0x40..=0x7E | 0xA1..=0xFE) {
                        let pointer = (leading - 0x81) as usize * 157 + (b - offset) as usize;
                        match pointer {
                            1133 => return Step::Two('\u{00CA}', '\u{0304}'),
                            1135 => return Step::Two('\u{00CA}', '\u{030C}'),
                            1164 => return Step::Two('\u{00EA}', '\u{0304}'),
                            1166 => return Step::Two('\u{00EA}', '\u{030C}'),
                            _ => {}
                        }
                        if let Some(c) = code_point(Index::Big5, pointer) {
                            return Step::One(c);
                        }
                    }
                    if b < 0x80 {
                        back(restore, &[b]);
                    }
                    return Step::Error;
                }
                match b {
                    0x00..=0x7F => Step::One(b as char),
                    0x81..=0xFE => {
                        self.a = b;
                        Step::Continue
                    }
                    _ => Step::Error,
                }
            }
            Encoding::EucKr => {
                let Some(b) = byte else {
                    if self.a != 0 {
                        self.a = 0;
                        return Step::Error;
                    }
                    return Step::Finished;
                };
                if self.a != 0 {
                    let leading = self.a;
                    self.a = 0;
                    if (0x41..=0xFE).contains(&b) {
                        let pointer = (leading - 0x81) as usize * 190 + (b - 0x41) as usize;
                        if let Some(c) = code_point(Index::EucKr, pointer) {
                            return Step::One(c);
                        }
                    }
                    if b < 0x80 {
                        back(restore, &[b]);
                    }
                    return Step::Error;
                }
                match b {
                    0x00..=0x7F => Step::One(b as char),
                    0x81..=0xFE => {
                        self.a = b;
                        Step::Continue
                    }
                    _ => Step::Error,
                }
            }
            Encoding::EucJp => {
                let Some(b) = byte else {
                    if self.a != 0 {
                        self.a = 0;
                        return Step::Error;
                    }
                    return Step::Finished;
                };
                if self.a == 0x8E && (0xA1..=0xDF).contains(&b) {
                    self.a = 0;
                    return cp(0xFF61 - 0xA1 + b as u32);
                }
                if self.a == 0x8F && (0xA1..=0xFE).contains(&b) {
                    self.d = 1;
                    self.a = b;
                    return Step::Continue;
                }
                if self.a != 0 {
                    let leading = self.a;
                    self.a = 0;
                    let mut c = None;
                    if (0xA1..=0xFE).contains(&leading) && (0xA1..=0xFE).contains(&b) {
                        let pointer = (leading - 0xA1) as usize * 94 + (b - 0xA1) as usize;
                        c = code_point(if self.d == 0 { Index::Jis0208 } else { Index::Jis0212 }, pointer);
                    }
                    self.d = 0;
                    if let Some(c) = c {
                        return Step::One(c);
                    }
                    if b < 0x80 {
                        back(restore, &[b]);
                    }
                    return Step::Error;
                }
                match b {
                    0x00..=0x7F => Step::One(b as char),
                    0x8E | 0x8F | 0xA1..=0xFE => {
                        self.a = b;
                        Step::Continue
                    }
                    _ => Step::Error,
                }
            }
            Encoding::ShiftJis => {
                let Some(b) = byte else {
                    if self.a != 0 {
                        self.a = 0;
                        return Step::Error;
                    }
                    return Step::Finished;
                };
                if self.a != 0 {
                    let leading = self.a;
                    self.a = 0;
                    let offset = if b < 0x7F { 0x40 } else { 0x41 };
                    let leading_offset = if leading < 0xA0 { 0x81 } else { 0xC1 };
                    if matches!(b, 0x40..=0x7E | 0x80..=0xFC) {
                        let pointer = (leading - leading_offset) as usize * 188 + (b - offset) as usize;
                        if (8836..=10715).contains(&pointer) {
                            return cp(0xE000 - 8836 + pointer as u32);
                        }
                        if let Some(c) = code_point(Index::Jis0208, pointer) {
                            return Step::One(c);
                        }
                    }
                    if b < 0x80 {
                        back(restore, &[b]);
                    }
                    return Step::Error;
                }
                match b {
                    0x00..=0x80 => Step::One(b as char),
                    0xA1..=0xDF => cp(0xFF61 - 0xA1 + b as u32),
                    0x81..=0x9F | 0xE0..=0xFC => {
                        self.a = b;
                        Step::Continue
                    }
                    _ => Step::Error,
                }
            }
            Encoding::Iso2022Jp => self.iso_2022_jp(byte, restore, back),
            // UTF-8 and UTF-16 are decoded elsewhere; never reached.
            Encoding::Utf8 | Encoding::Utf16Le | Encoding::Utf16Be => Step::Finished,
        }
    }

    fn gb18030(&mut self, byte: Option<u8>, restore: &mut Vec<u8>, back: fn(&mut Vec<u8>, &[u8])) -> Step {
        let (first, second, third) = (self.a, self.b, self.c);
        let Some(b) = byte else {
            if first == 0 && second == 0 && third == 0 {
                return Step::Finished;
            }
            (self.a, self.b, self.c) = (0, 0, 0);
            return Step::Error;
        };
        if third != 0 {
            (self.a, self.b, self.c) = (0, 0, 0);
            if !(0x30..=0x39).contains(&b) {
                back(restore, &[second, third, b]);
                return Step::Error;
            }
            let pointer = (first as u32 - 0x81) * (10 * 126 * 10)
                + (second as u32 - 0x30) * (10 * 126)
                + (third as u32 - 0x81) * 10
                + b as u32
                - 0x30;
            return gb18030_ranges_code_point(pointer).map_or(Step::Error, Step::One);
        }
        if second != 0 {
            if (0x81..=0xFE).contains(&b) {
                self.c = b;
                return Step::Continue;
            }
            back(restore, &[second, b]);
            (self.a, self.b) = (0, 0);
            return Step::Error;
        }
        if first != 0 {
            if (0x30..=0x39).contains(&b) {
                self.b = b;
                return Step::Continue;
            }
            self.a = 0;
            let offset = if b < 0x7F { 0x40 } else { 0x41 };
            if matches!(b, 0x40..=0x7E | 0x80..=0xFE) {
                let pointer = (first - 0x81) as usize * 190 + (b - offset) as usize;
                if let Some(c) = code_point(Index::Gb18030, pointer) {
                    return Step::One(c);
                }
            }
            if b < 0x80 {
                back(restore, &[b]);
            }
            return Step::Error;
        }
        match b {
            0x00..=0x7F => Step::One(b as char),
            0x80 => Step::One('\u{20AC}'),
            0x81..=0xFE => {
                self.a = b;
                Step::Continue
            }
            _ => Step::Error,
        }
    }

    fn iso_2022_jp(&mut self, byte: Option<u8>, restore: &mut Vec<u8>, back: fn(&mut Vec<u8>, &[u8])) -> Step {
        let state = self.b;
        match state {
            ASCII | ROMAN | KATAKANA | LEAD => {
                let Some(b) = byte else { return Step::Finished };
                if b == 0x1B {
                    self.b = ESCAPE_START;
                    return Step::Continue;
                }
                self.d = 0;
                match (state, b) {
                    (ASCII, 0x00..=0x7F) if b != 0x0E && b != 0x0F => Step::One(b as char),
                    (ROMAN, 0x5C) => Step::One('\u{00A5}'),
                    (ROMAN, 0x7E) => Step::One('\u{203E}'),
                    (ROMAN, 0x00..=0x7F) if b != 0x0E && b != 0x0F => Step::One(b as char),
                    (KATAKANA, 0x21..=0x5F) => Step::One(char::from_u32(0xFF61 - 0x21 + b as u32).unwrap()),
                    (LEAD, 0x21..=0x7E) => {
                        self.a = b;
                        self.b = TRAIL;
                        Step::Continue
                    }
                    _ => Step::Error,
                }
            }
            TRAIL => match byte {
                Some(0x1B) => {
                    self.b = ESCAPE_START;
                    Step::Error
                }
                Some(b @ 0x21..=0x7E) => {
                    self.b = LEAD;
                    let pointer = (self.a - 0x21) as usize * 94 + (b - 0x21) as usize;
                    code_point(Index::Jis0208, pointer).map_or(Step::Error, Step::One)
                }
                _ => {
                    self.b = LEAD;
                    Step::Error
                }
            },
            ESCAPE_START => {
                if let Some(b @ (0x24 | 0x28)) = byte {
                    self.a = b;
                    self.b = ESCAPE;
                    return Step::Continue;
                }
                if let Some(b) = byte {
                    back(restore, &[b]);
                }
                self.d = 0;
                self.b = self.c;
                Step::Error
            }
            _ => {
                // Escape.
                let leading = self.a;
                self.a = 0;
                let next = match (leading, byte) {
                    (0x28, Some(0x42)) => Some(ASCII),
                    (0x28, Some(0x4A)) => Some(ROMAN),
                    (0x28, Some(0x49)) => Some(KATAKANA),
                    (0x24, Some(0x40 | 0x42)) => Some(LEAD),
                    _ => None,
                };
                if let Some(next) = next {
                    self.b = next;
                    self.c = next;
                    let output = self.d;
                    self.d = 1;
                    return if output == 0 { Step::Continue } else { Step::Error };
                }
                match byte {
                    None => back(restore, &[leading]),
                    Some(b) => back(restore, &[leading, b]),
                }
                self.d = 0;
                self.b = self.c;
                Step::Error
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Encoders.

/// What an encoder produces: bytes, or a code point the encoding does not
/// have (an "error with code point").
#[derive(Debug, PartialEq)]
pub enum Encoded<'a> {
    Bytes(&'a [u8]),
    Unmappable(char),
}

/// Run `encoding`'s encoder over `input` (which must not be UTF-16 or
/// replacement: see [`Encoding::output_encoding`]).
pub(super) fn encode_with(encoding: Encoding, input: &str, sink: &mut dyn FnMut(Encoded)) {
    let one = |c: char, sink: &mut dyn FnMut(Encoded)| sink(Encoded::Unmappable(c));
    match encoding {
        Encoding::Utf8 | Encoding::Utf16Le | Encoding::Utf16Be | Encoding::Replacement => sink(Encoded::Bytes(input.as_bytes())),
        Encoding::SingleByte(i) => {
            let table = SINGLE_BYTE[i as usize].table;
            for c in input.chars() {
                if (c as u32) < 0x80 {
                    sink(Encoded::Bytes(&[c as u8]));
                } else if let Some(p) = table.iter().position(|&t| t as u32 == c as u32 && t != 0xFFFD) {
                    sink(Encoded::Bytes(&[p as u8 + 0x80]));
                } else {
                    one(c, sink);
                }
            }
        }
        Encoding::XUserDefined => {
            for c in input.chars() {
                match c as u32 {
                    0..=0x7F => sink(Encoded::Bytes(&[c as u8])),
                    v @ 0xF780..=0xF7FF => sink(Encoded::Bytes(&[(v - 0xF780 + 0x80) as u8])),
                    _ => one(c, sink),
                }
            }
        }
        Encoding::Gbk | Encoding::Gb18030 => {
            let gbk = encoding == Encoding::Gbk;
            for c in input.chars() {
                let v = c as u32;
                if v < 0x80 {
                    sink(Encoded::Bytes(&[v as u8]));
                    continue;
                }
                if v == 0xE5E5 {
                    one(c, sink);
                    continue;
                }
                if gbk && v == 0x20AC {
                    sink(Encoded::Bytes(&[0x80]));
                    continue;
                }
                if let Some(&(_, b1, b2)) = GB18030_PUA.iter().find(|&&(p, _, _)| p == v) {
                    sink(Encoded::Bytes(&[b1, b2]));
                    continue;
                }
                if let Some(pointer) = pointer_of(Reverse::Gb18030, c) {
                    let trailing = (pointer % 190) as u8;
                    let offset = if trailing < 0x3F { 0x40 } else { 0x41 };
                    sink(Encoded::Bytes(&[(pointer / 190 + 0x81) as u8, trailing + offset]));
                    continue;
                }
                if gbk {
                    one(c, sink);
                    continue;
                }
                let mut pointer = gb18030_ranges_pointer(c);
                let b1 = pointer / (10 * 126 * 10);
                pointer %= 10 * 126 * 10;
                let b2 = pointer / (10 * 126);
                pointer %= 10 * 126;
                let b3 = pointer / 10;
                let b4 = pointer % 10;
                sink(Encoded::Bytes(&[(b1 + 0x81) as u8, (b2 + 0x30) as u8, (b3 + 0x81) as u8, (b4 + 0x30) as u8]));
            }
        }
        Encoding::Big5 => {
            for c in input.chars() {
                if (c as u32) < 0x80 {
                    sink(Encoded::Bytes(&[c as u8]));
                    continue;
                }
                match pointer_of(Reverse::Big5, c) {
                    Some(pointer) => {
                        let trailing = (pointer % 157) as u8;
                        let offset = if trailing < 0x3F { 0x40 } else { 0x62 };
                        sink(Encoded::Bytes(&[(pointer / 157 + 0x81) as u8, trailing + offset]));
                    }
                    None => one(c, sink),
                }
            }
        }
        Encoding::EucKr => {
            for c in input.chars() {
                if (c as u32) < 0x80 {
                    sink(Encoded::Bytes(&[c as u8]));
                    continue;
                }
                match pointer_of(Reverse::EucKr, c) {
                    Some(pointer) => sink(Encoded::Bytes(&[(pointer / 190 + 0x81) as u8, (pointer % 190 + 0x41) as u8])),
                    None => one(c, sink),
                }
            }
        }
        Encoding::EucJp => {
            for c in input.chars() {
                match c as u32 {
                    0..=0x7F => sink(Encoded::Bytes(&[c as u8])),
                    0xA5 => sink(Encoded::Bytes(&[0x5C])),
                    0x203E => sink(Encoded::Bytes(&[0x7E])),
                    v @ 0xFF61..=0xFF9F => sink(Encoded::Bytes(&[0x8E, (v - 0xFF61 + 0xA1) as u8])),
                    _ => {
                        let c2 = if c == '\u{2212}' { '\u{FF0D}' } else { c };
                        match pointer_of(Reverse::Jis0208, c2) {
                            Some(pointer) => sink(Encoded::Bytes(&[(pointer / 94 + 0xA1) as u8, (pointer % 94 + 0xA1) as u8])),
                            None => one(c, sink),
                        }
                    }
                }
            }
        }
        Encoding::ShiftJis => {
            for c in input.chars() {
                match c as u32 {
                    0..=0x80 => sink(Encoded::Bytes(&[c as u8])),
                    0xA5 => sink(Encoded::Bytes(&[0x5C])),
                    0x203E => sink(Encoded::Bytes(&[0x7E])),
                    v @ 0xFF61..=0xFF9F => sink(Encoded::Bytes(&[(v - 0xFF61 + 0xA1) as u8])),
                    _ => {
                        let c2 = if c == '\u{2212}' { '\u{FF0D}' } else { c };
                        match pointer_of(Reverse::ShiftJis, c2) {
                            Some(pointer) => {
                                let lead = pointer / 188;
                                let lead_offset = if lead < 0x1F { 0x81 } else { 0xC1 };
                                let trail = pointer % 188;
                                let offset = if trail < 0x3F { 0x40 } else { 0x41 };
                                sink(Encoded::Bytes(&[(lead + lead_offset) as u8, (trail + offset) as u8]));
                            }
                            None => one(c, sink),
                        }
                    }
                }
            }
        }
        Encoding::Iso2022Jp => iso_2022_jp_encode(input, sink),
    }
}

/// The gb18030 encoder's side table (Private Use code points that keep
/// their GB18030-2005 two-byte sequences).
static GB18030_PUA: [(u32, u8, u8); 18] = [
    (0xE78D, 0xA6, 0xD9),
    (0xE78E, 0xA6, 0xDA),
    (0xE78F, 0xA6, 0xDB),
    (0xE790, 0xA6, 0xDC),
    (0xE791, 0xA6, 0xDD),
    (0xE792, 0xA6, 0xDE),
    (0xE793, 0xA6, 0xDF),
    (0xE794, 0xA6, 0xEC),
    (0xE795, 0xA6, 0xED),
    (0xE796, 0xA6, 0xF3),
    (0xE81E, 0xFE, 0x59),
    (0xE826, 0xFE, 0x61),
    (0xE82B, 0xFE, 0x66),
    (0xE82C, 0xFE, 0x67),
    (0xE832, 0xFE, 0x6D),
    (0xE843, 0xFE, 0x7E),
    (0xE854, 0xFE, 0x90),
    (0xE864, 0xFE, 0xA0),
];

fn iso_2022_jp_encode(input: &str, sink: &mut dyn FnMut(Encoded)) {
    #[derive(PartialEq, Clone, Copy)]
    enum State {
        Ascii,
        Roman,
        Jis0208,
    }
    let mut state = State::Ascii;
    for c in input.chars() {
        // A restored code point goes round again.
        loop {
            let v = c as u32;
            if matches!(state, State::Ascii | State::Roman) && matches!(v, 0x0E | 0x0F | 0x1B) {
                sink(Encoded::Unmappable('\u{FFFD}'));
                break;
            }
            if state == State::Ascii && v < 0x80 {
                sink(Encoded::Bytes(&[v as u8]));
                break;
            }
            if state == State::Roman && ((v < 0x80 && v != 0x5C && v != 0x7E) || v == 0xA5 || v == 0x203E) {
                let b = match v {
                    0xA5 => 0x5C,
                    0x203E => 0x7E,
                    _ => v as u8,
                };
                sink(Encoded::Bytes(&[b]));
                break;
            }
            if v < 0x80 && state != State::Ascii {
                state = State::Ascii;
                sink(Encoded::Bytes(b"\x1B\x28\x42"));
                continue;
            }
            if (v == 0xA5 || v == 0x203E) && state != State::Roman {
                state = State::Roman;
                sink(Encoded::Bytes(b"\x1B\x28\x4A"));
                continue;
            }
            let mut v2 = if v == 0x2212 { 0xFF0D } else { v };
            if (0xFF61..=0xFF9F).contains(&v2) {
                v2 = tables::ISO_2022_JP_KATAKANA[(v2 - 0xFF61) as usize] as u32;
            }
            let pointer = char::from_u32(v2).and_then(|c2| pointer_of(Reverse::Jis0208, c2));
            let Some(pointer) = pointer else {
                if state == State::Jis0208 {
                    state = State::Ascii;
                    sink(Encoded::Bytes(b"\x1B\x28\x42"));
                    continue;
                }
                sink(Encoded::Unmappable(c));
                break;
            };
            if state != State::Jis0208 {
                state = State::Jis0208;
                sink(Encoded::Bytes(b"\x1B\x24\x42"));
                continue;
            }
            sink(Encoded::Bytes(&[(pointer / 94 + 0x21) as u8, (pointer % 94 + 0x21) as u8]));
            break;
        }
    }
    if state != State::Ascii {
        sink(Encoded::Bytes(b"\x1B\x28\x42"));
    }
}
