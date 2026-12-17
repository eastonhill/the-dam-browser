//! The local time zone of `Date`.
//!
//! A zone is what a TZif file (RFC 8536, the files of the tz database, as
//! in `/usr/share/zoneinfo`) says: the times at which the offset from UTC
//! changed, and a POSIX `TZ` rule for the time after the last of them.
//! The embedder reads the file and sets the zone for the thread its
//! runtime is on ([`set_local`]); without one, local time is UTC.

use std::cell::RefCell;
use std::rc::Rc;

/// An offset from UTC in seconds (east is positive) and its abbreviation.
#[derive(Clone, Debug, PartialEq)]
struct Kind {
    offset: i32,
    abbreviation: String,
}

/// When daylight time starts or ends: `Mm.w.d/time`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Change {
    month: u32,
    /// 1 to 4, or 5 for the last week of the month.
    week: u32,
    /// 0 is Sunday.
    weekday: u32,
    /// Seconds after local midnight.
    time: i32,
}

#[derive(Clone, Debug, PartialEq)]
struct Rule {
    standard: Kind,
    daylight: Option<(Kind, Change, Change)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TimeZone {
    name: String,
    /// (UTC seconds, the kind from then on), in order.
    transitions: Vec<(i64, usize)>,
    kinds: Vec<Kind>,
    rule: Option<Rule>,
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn year_of(days: i64) -> i64 {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    yoe + era * 400 + i64::from(mp >= 10)
}

impl Change {
    /// The change in `year`, in seconds of local time since the epoch.
    fn local_seconds(&self, year: i64) -> i64 {
        let first = days_from_civil(year, self.month, 1);
        let first_weekday = (first + 4).rem_euclid(7) as u32;
        let mut day = 1 + (self.weekday + 7 - first_weekday) % 7 + (self.week - 1) * 7;
        let (ny, nm) = if self.month == 12 { (year + 1, 1) } else { (year, self.month + 1) };
        let length = (days_from_civil(ny, nm, 1) - first) as u32;
        while day > length {
            day -= 7;
        }
        (first + i64::from(day) - 1) * 86_400 + i64::from(self.time)
    }
}

impl Rule {
    fn at(&self, utc: i64) -> &Kind {
        let Some((daylight, start, end)) = &self.daylight else { return &self.standard };
        let year = year_of(utc.div_euclid(86_400));
        let starts = start.local_seconds(year) - i64::from(self.standard.offset);
        let ends = end.local_seconds(year) - i64::from(daylight.offset);
        let in_daylight = if starts <= ends { starts <= utc && utc < ends } else { !(ends <= utc && utc < starts) };
        if in_daylight { daylight } else { &self.standard }
    }

    /// A POSIX `TZ` value such as `CET-1CEST,M3.5.0,M10.5.0/3`.
    fn parse(text: &str) -> Option<Rule> {
        let b = text.as_bytes();
        let mut i = 0;
        let name = |i: &mut usize| -> Option<String> {
            let start = *i;
            if b.get(*i) == Some(&b'<') {
                while *i < b.len() && b[*i] != b'>' {
                    *i += 1;
                }
                *i += 1;
                return text.get(start + 1..*i - 1).map(str::to_string);
            }
            while *i < b.len() && b[*i].is_ascii_alphabetic() {
                *i += 1;
            }
            (*i - start >= 3).then(|| text[start..*i].to_string())
        };
        // [+-]hh[:mm[:ss]] in seconds.
        let time = |i: &mut usize| -> Option<i32> {
            let negative = match b.get(*i) {
                Some(b'-') => {
                    *i += 1;
                    true
                }
                Some(b'+') => {
                    *i += 1;
                    false
                }
                _ => false,
            };
            let mut total = 0;
            for (n, unit) in [3600, 60, 1].into_iter().enumerate() {
                if n > 0 {
                    if b.get(*i) != Some(&b':') {
                        break;
                    }
                    *i += 1;
                }
                let start = *i;
                let mut v = 0i32;
                while *i < b.len() && b[*i].is_ascii_digit() {
                    v = v * 10 + i32::from(b[*i] - b'0');
                    *i += 1;
                }
                if *i == start {
                    return None;
                }
                total += v * unit;
            }
            Some(if negative { -total } else { total })
        };
        let change = |i: &mut usize| -> Option<Change> {
            if b.get(*i) != Some(&b',') || b.get(*i + 1) != Some(&b'M') {
                return None;
            }
            *i += 2;
            let mut fields = [0u32; 3];
            for (n, field) in fields.iter_mut().enumerate() {
                if n > 0 {
                    if b.get(*i) != Some(&b'.') {
                        return None;
                    }
                    *i += 1;
                }
                let start = *i;
                while *i < b.len() && b[*i].is_ascii_digit() {
                    *field = *field * 10 + u32::from(b[*i] - b'0');
                    *i += 1;
                }
                if *i == start {
                    return None;
                }
            }
            let mut at = 7200;
            if b.get(*i) == Some(&b'/') {
                *i += 1;
                at = time(i)?;
            }
            let [month, week, weekday] = fields;
            ((1..=12).contains(&month) && (1..=5).contains(&week) && weekday <= 6).then_some(Change { month, week, weekday, time: at })
        };
        let standard_name = name(&mut i)?;
        // POSIX offsets count west of Greenwich.
        let standard = Kind { offset: -time(&mut i)?, abbreviation: standard_name };
        if i >= b.len() {
            return Some(Rule { standard, daylight: None });
        }
        let daylight_name = name(&mut i)?;
        let offset = if b.get(i).is_some_and(|c| *c != b',') { -time(&mut i)? } else { standard.offset + 3600 };
        let (start, end) = (change(&mut i)?, change(&mut i)?);
        Some(Rule { standard, daylight: Some((Kind { offset, abbreviation: daylight_name }, start, end)) })
    }
}

impl TimeZone {
    /// The zone a TZif file describes. `name` is the zone's name in the
    /// tz database ("Europe/Stockholm").
    pub fn from_tzif(name: &str, data: &[u8]) -> Option<TimeZone> {
        let u32_at = |at: usize| data.get(at..at + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize);
        // The header: magic, version, and six counts.
        let header = |at: usize| -> Option<[usize; 6]> {
            if data.get(at..at + 4)? != b"TZif" {
                return None;
            }
            let mut counts = [0; 6];
            for (n, c) in counts.iter_mut().enumerate() {
                *c = u32_at(at + 20 + n * 4)?;
            }
            Some(counts)
        };
        let version = *data.get(4)?;
        let [isut, isstd, leap, times, types, chars] = header(0)?;
        let (mut at, mut width, mut counts) = (44, 4, [isut, isstd, leap, times, types, chars]);
        if version >= b'2' {
            // The same again with 64-bit times, after the 32-bit block.
            at = 44 + times * 5 + types * 6 + chars + leap * 8 + isstd + isut;
            counts = header(at)?;
            at += 44;
            width = 8;
        }
        let [isut, isstd, leap, times, types, chars] = counts;
        let time_at = |at: usize| -> Option<i64> {
            let b = data.get(at..at + width)?;
            Some(if width == 8 { i64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) } else { i64::from(i32::from_be_bytes([b[0], b[1], b[2], b[3]])) })
        };
        let indexes = at + times * width;
        let kinds_at = indexes + times;
        let names_at = kinds_at + types * 6;
        let names = data.get(names_at..names_at + chars)?;
        let mut kinds = Vec::with_capacity(types);
        for n in 0..types {
            let k = data.get(kinds_at + n * 6..kinds_at + n * 6 + 6)?;
            let offset = i32::from_be_bytes([k[0], k[1], k[2], k[3]]);
            let from = usize::from(k[5]);
            let end = names.get(from..)?.iter().position(|&c| c == 0).map_or(names.len(), |p| from + p);
            kinds.push(Kind { offset, abbreviation: String::from_utf8_lossy(&names[from..end]).into_owned() });
        }
        if kinds.is_empty() {
            return None;
        }
        let mut transitions = Vec::with_capacity(times);
        for n in 0..times {
            let kind = usize::from(*data.get(indexes + n)?);
            if kind >= kinds.len() {
                return None;
            }
            transitions.push((time_at(at + n * width)?, kind));
        }
        let footer = names_at + chars + leap * (width + 4) + isstd + isut;
        let rule = (version >= b'2')
            .then(|| data.get(footer..))
            .flatten()
            .and_then(|f| std::str::from_utf8(f).ok())
            .and_then(|f| f.trim_matches('\n').lines().next().and_then(Rule::parse));
        Some(TimeZone { name: name.to_string(), transitions, kinds, rule })
    }

    /// The zone of a POSIX `TZ` rule alone.
    pub fn from_rule(name: &str, rule: &str) -> Option<TimeZone> {
        let rule = Rule::parse(rule)?;
        Some(TimeZone { name: name.to_string(), transitions: Vec::new(), kinds: vec![rule.standard.clone()], rule: Some(rule) })
    }

    /// The zone of a list of changes, for systems without TZif files: the
    /// offset (seconds east of UTC) and abbreviation before the first change,
    /// then each change as (UTC seconds, offset, abbreviation), in order.
    /// After the last change its offset holds.
    pub fn from_changes(name: &str, first: (i32, String), changes: &[(i64, i32, String)]) -> TimeZone {
        let mut kinds = vec![Kind { offset: first.0, abbreviation: first.1 }];
        let mut transitions = Vec::with_capacity(changes.len());
        for (at, offset, abbreviation) in changes {
            let kind = Kind { offset: *offset, abbreviation: abbreviation.clone() };
            let index = kinds.iter().position(|k| *k == kind).unwrap_or_else(|| {
                kinds.push(kind);
                kinds.len() - 1
            });
            transitions.push((*at, index));
        }
        TimeZone { name: name.to_string(), transitions, kinds, rule: None }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn at(&self, utc: i64) -> &Kind {
        match self.transitions.partition_point(|&(t, _)| t <= utc) {
            0 if self.transitions.is_empty() => self.rule.as_ref().map_or(&self.kinds[0], |r| r.at(utc)),
            // Before the first change: the first kind (local mean time).
            0 => &self.kinds[0],
            n if n == self.transitions.len() => self.rule.as_ref().map_or(&self.kinds[self.transitions[n - 1].1], |r| r.at(utc)),
            n => &self.kinds[self.transitions[n - 1].1],
        }
    }

    /// Seconds east of UTC at a time (in UTC seconds), and the abbreviation there.
    pub fn offset_at(&self, utc: i64) -> (i32, &str) {
        let kind = self.at(utc);
        (kind.offset, &kind.abbreviation)
    }
}

thread_local! {
    static LOCAL: RefCell<Option<Rc<TimeZone>>> = const { RefCell::new(None) };
}

/// Set the local time zone of the runtimes on this thread (`None`: UTC).
pub fn set_local(zone: Option<TimeZone>) {
    LOCAL.with(|l| *l.borrow_mut() = zone.map(Rc::new));
}

/// The name of this thread's local time zone ("UTC" when none is set).
pub fn local_name() -> String {
    LOCAL.with(|l| l.borrow().as_ref().map_or_else(|| "UTC".to_string(), |z| z.name.clone()))
}

/// Milliseconds east of UTC in local time at `t` (ms since the epoch, UTC),
/// and the zone's abbreviation then.
pub(crate) fn local_offset(t: f64) -> (f64, String) {
    LOCAL.with(|l| match l.borrow().as_ref() {
        Some(zone) if t.is_finite() => {
            let (offset, abbreviation) = zone.offset_at((t / 1000.0).floor() as i64);
            (f64::from(offset) * 1000.0, abbreviation.to_string())
        }
        Some(_) => (0.0, String::new()),
        None => (0.0, "UTC".to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_rules_give_offsets_through_the_year() {
        let zone = TimeZone::from_rule("Europe/Stockholm", "CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        // 2026-01-15 12:00 UTC: winter.
        assert_eq!(zone.offset_at(1_768_478_400), (3600, "CET"));
        // 2026-07-01 12:00 UTC: summer.
        assert_eq!(zone.offset_at(1_782_907_200), (7200, "CEST"));
        // Summer time starts 2026-03-29 01:00 UTC and ends 2026-10-25 01:00 UTC.
        assert_eq!(zone.offset_at(1_774_746_000 - 1).0, 3600);
        assert_eq!(zone.offset_at(1_774_746_000).0, 7200);
        assert_eq!(zone.offset_at(1_792_890_000 - 1).0, 7200);
        assert_eq!(zone.offset_at(1_792_890_000).0, 3600);
        // The southern hemisphere: daylight time over the new year.
        let sydney = TimeZone::from_rule("Australia/Sydney", "AEST-10AEDT,M10.1.0,M4.1.0/3").unwrap();
        assert_eq!(sydney.offset_at(1_768_478_400), (39_600, "AEDT"));
        assert_eq!(sydney.offset_at(1_782_907_200), (36_000, "AEST"));
        // No daylight time, a name in angle brackets, minutes in the offset.
        assert_eq!(TimeZone::from_rule("Asia/Kolkata", "IST-5:30").unwrap().offset_at(0), (19_800, "IST"));
        assert_eq!(TimeZone::from_rule("x", "<-03>3").unwrap().offset_at(0), (-10_800, "-03"));
        assert!(TimeZone::from_rule("x", "nonsense!").is_none());
    }

    #[test]
    fn tzif_files_are_read() {
        // A version 2 file with one transition (to +01:00 "CET" at t = 1000)
        // and a rule for later.
        let block = |width: usize| {
            let mut b = b"TZif2".to_vec();
            b.extend([0; 15]);
            for count in [0u32, 0, 0, 1, 2, 8] {
                b.extend(count.to_be_bytes());
            }
            if width == 8 { b.extend(1000i64.to_be_bytes()) } else { b.extend(1000i32.to_be_bytes()) }
            b.push(1);
            b.extend(0i32.to_be_bytes());
            b.extend([0, 0]);
            b.extend(3600i32.to_be_bytes());
            b.extend([0, 4]);
            b.extend(b"LMT\0CET\0");
            b
        };
        let mut file = block(4);
        file.extend(block(8));
        file.extend(b"\nCET-1CEST,M3.5.0,M10.5.0/3\n");
        let zone = TimeZone::from_tzif("Europe/Stockholm", &file).unwrap();
        assert_eq!(zone.name(), "Europe/Stockholm");
        assert_eq!(zone.offset_at(999), (0, "LMT"));
        assert_eq!(zone.offset_at(1_782_907_200), (7200, "CEST"));
        assert!(TimeZone::from_tzif("x", b"not a zone").is_none());
        assert!(TimeZone::from_tzif("x", &file[..60]).is_none());
    }

    #[test]
    fn lists_of_changes_give_zones() {
        let changes = [(1000, 7200, "CEST".to_string()), (2000, 3600, "CET".to_string()), (3000, 7200, "CEST".to_string())];
        let zone = TimeZone::from_changes("Europe/Stockholm", (3600, "CET".to_string()), &changes);
        assert_eq!(zone.name(), "Europe/Stockholm");
        assert_eq!(zone.offset_at(999), (3600, "CET"));
        assert_eq!(zone.offset_at(1000), (7200, "CEST"));
        assert_eq!(zone.offset_at(2500), (3600, "CET"));
        assert_eq!(zone.offset_at(99_999), (7200, "CEST"));
        // The same kind is kept once.
        assert_eq!(zone.kinds.len(), 2);
    }
}
