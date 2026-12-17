//! Time zones on Windows, which has no tz database files: from the ICU that
//! Windows itself carries (`icu.dll`, Windows 10 1903 and later), loaded at
//! run time so the browser still starts (with UTC as local time) without it.
//!
//! A zone is read as the list of its offset changes from 1900 to 2100,
//! which [`TimeZone::from_changes`] turns into a zone like a TZif file's.

use slop_js::timezone::TimeZone;
use std::ffi::{c_char, c_void};
use std::sync::OnceLock;

type UChar = u16;
type UErrorCode = i32;
type UBool = i8;
type UCalendar = c_void;

const UCAL_GREGORIAN: i32 = 1;
const UCAL_ZONE_OFFSET: i32 = 15;
const UCAL_DST_OFFSET: i32 = 16;
const UCAL_TZ_TRANSITION_NEXT: i32 = 0;
const UCAL_SHORT_STANDARD: i32 = 1;
const UCAL_SHORT_DST: i32 = 3;

/// 1900-01-01 and 2100-01-01, in ms since the epoch.
const FROM_MS: f64 = -2_208_988_800_000.0;
const UNTIL_MS: f64 = 4_102_444_800_000.0;

/// The `ucal_*` functions used here.
struct Icu {
    get_default_time_zone: unsafe extern "C" fn(*mut UChar, i32, *mut UErrorCode) -> i32,
    get_canonical_time_zone_id: unsafe extern "C" fn(*const UChar, i32, *mut UChar, i32, *mut UBool, *mut UErrorCode) -> i32,
    open: unsafe extern "C" fn(*const UChar, i32, *const c_char, i32, *mut UErrorCode) -> *mut UCalendar,
    close: unsafe extern "C" fn(*mut UCalendar),
    set_millis: unsafe extern "C" fn(*mut UCalendar, f64, *mut UErrorCode),
    get: unsafe extern "C" fn(*const UCalendar, i32, *mut UErrorCode) -> i32,
    get_time_zone_transition_date: unsafe extern "C" fn(*const UCalendar, i32, *mut f64, *mut UErrorCode) -> UBool,
    get_time_zone_display_name: unsafe extern "C" fn(*const UCalendar, i32, *const c_char, *mut UChar, i32, *mut UErrorCode) -> i32,
}

unsafe extern "system" {
    fn LoadLibraryW(name: *const u16) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
}

fn icu() -> Option<&'static Icu> {
    static ICU: OnceLock<Option<Icu>> = OnceLock::new();
    ICU.get_or_init(|| {
        let name: Vec<u16> = "icu.dll".encode_utf16().chain(Some(0)).collect();
        // SAFETY: a NUL-terminated name; the module is never freed, so the
        // function pointers stay valid for the life of the process.
        let module = unsafe { LoadLibraryW(name.as_ptr()) };
        if module.is_null() {
            return None;
        }
        macro_rules! function {
            ($name:literal) => {{
                // SAFETY: a NUL-terminated name in a loaded module.
                let f = unsafe { GetProcAddress(module, concat!($name, "\0").as_ptr().cast()) };
                if f.is_null() {
                    return None;
                }
                // SAFETY: the signature is the one ICU's C API declares for this name.
                unsafe { std::mem::transmute::<*mut c_void, _>(f) }
            }};
        }
        Some(Icu {
            get_default_time_zone: function!("ucal_getDefaultTimeZone"),
            get_canonical_time_zone_id: function!("ucal_getCanonicalTimeZoneID"),
            open: function!("ucal_open"),
            close: function!("ucal_close"),
            set_millis: function!("ucal_setMillis"),
            get: function!("ucal_get"),
            get_time_zone_transition_date: function!("ucal_getTimeZoneTransitionDate"),
            get_time_zone_display_name: function!("ucal_getTimeZoneDisplayName"),
        })
    })
    .as_ref()
}

fn succeeded(status: UErrorCode) -> bool {
    status <= 0
}

/// The tz database name of the system's time zone ("Europe/Stockholm").
pub fn system_zone_name() -> Option<String> {
    let icu = icu()?;
    let mut buffer = [0u16; 128];
    let mut status = 0;
    // SAFETY: the buffer and its length match.
    let len = unsafe { (icu.get_default_time_zone)(buffer.as_mut_ptr(), buffer.len() as i32, &mut status) };
    (succeeded(status) && len > 0 && (len as usize) < buffer.len()).then(|| String::from_utf16_lossy(&buffer[..len as usize]))
}

/// The zone the tz database calls `name`; `None` for a name ICU does not know
/// as a zone (ICU itself would quietly give GMT for one).
pub fn zone(name: &str) -> Option<TimeZone> {
    let icu = icu()?;
    let id: Vec<u16> = name.encode_utf16().collect();
    let mut canonical = [0u16; 128];
    let (mut system, mut status) = (0, 0);
    // SAFETY: the pointers and lengths match.
    unsafe { (icu.get_canonical_time_zone_id)(id.as_ptr(), id.len() as i32, canonical.as_mut_ptr(), canonical.len() as i32, &mut system, &mut status) };
    if !succeeded(status) || system == 0 {
        return None;
    }
    // SAFETY: the id and its length match; the locale is NUL-terminated.
    let calendar = unsafe { (icu.open)(id.as_ptr(), id.len() as i32, c"en_US".as_ptr(), UCAL_GREGORIAN, &mut status) };
    if calendar.is_null() || !succeeded(status) {
        return None;
    }
    let calendar = Calendar { icu, calendar };
    let first = calendar.kind_at(FROM_MS)?;
    let mut changes = Vec::new();
    let mut at = FROM_MS;
    // A zone changes about twice a year at most.
    while changes.len() < 1000 {
        let Some(next) = calendar.next_change(at) else { break };
        if next <= at || next >= UNTIL_MS {
            break;
        }
        let (offset, abbreviation) = calendar.kind_at(next)?;
        changes.push(((next / 1000.0).floor() as i64, offset, abbreviation));
        at = next;
    }
    Some(TimeZone::from_changes(name, first, &changes))
}

/// An open ICU calendar, closed when dropped.
struct Calendar {
    icu: &'static Icu,
    calendar: *mut UCalendar,
}

impl Drop for Calendar {
    fn drop(&mut self) {
        // SAFETY: opened by ucal_open and closed once.
        unsafe { (self.icu.close)(self.calendar) };
    }
}

impl Calendar {
    /// The offset (seconds east of UTC) and its abbreviation at `ms`.
    fn kind_at(&self, ms: f64) -> Option<(i32, String)> {
        let mut status = 0;
        // SAFETY: a live calendar.
        let (zone, daylight) = unsafe {
            (self.icu.set_millis)(self.calendar, ms, &mut status);
            ((self.icu.get)(self.calendar, UCAL_ZONE_OFFSET, &mut status), (self.icu.get)(self.calendar, UCAL_DST_OFFSET, &mut status))
        };
        if !succeeded(status) {
            return None;
        }
        let offset = (zone + daylight) / 1000;
        Some((offset, self.abbreviation(daylight != 0, offset)))
    }

    /// When the offset next changes after the calendar's time `ms`.
    fn next_change(&self, ms: f64) -> Option<f64> {
        let (mut status, mut next) = (0, 0.0);
        // SAFETY: a live calendar.
        let found = unsafe {
            (self.icu.set_millis)(self.calendar, ms, &mut status);
            (self.icu.get_time_zone_transition_date)(self.calendar, UCAL_TZ_TRANSITION_NEXT, &mut next, &mut status)
        };
        (found != 0 && succeeded(status)).then_some(next)
    }

    /// The zone's short name, as the tz database would give it: "CET" or
    /// "EST" where English has one, else the offset ("+03").
    fn abbreviation(&self, daylight: bool, offset: i32) -> String {
        let kind = if daylight { UCAL_SHORT_DST } else { UCAL_SHORT_STANDARD };
        for locale in [c"en_US", c"en_GB"] {
            let mut buffer = [0u16; 64];
            let mut status = 0;
            // SAFETY: the buffer and its length match; the locale is NUL-terminated.
            let len = unsafe { (self.icu.get_time_zone_display_name)(self.calendar, kind, locale.as_ptr(), buffer.as_mut_ptr(), buffer.len() as i32, &mut status) };
            if succeeded(status) && len > 0 && (len as usize) < buffer.len() {
                let name = String::from_utf16_lossy(&buffer[..len as usize]);
                // "GMT+1" and the like are not names.
                if name.chars().all(|c| c.is_ascii_uppercase()) && !name.starts_with("GMT") || name == "GMT" || name == "UTC" {
                    return name;
                }
            }
        }
        let (sign, offset) = if offset < 0 { ('-', -offset) } else { ('+', offset) };
        let (hours, minutes) = (offset / 3600, offset % 3600 / 60);
        if minutes == 0 { format!("{sign}{hours:02}") } else { format!("{sign}{hours:02}{minutes:02}") }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zones_come_from_windows_icu() {
        if icu().is_none() {
            return;
        }
        let stockholm = zone("Europe/Stockholm").expect("Europe/Stockholm");
        // 2026-01-15 12:00 UTC: winter; 2026-07-01 12:00 UTC: summer.
        assert_eq!(stockholm.offset_at(1_768_478_400).0, 3600);
        assert_eq!(stockholm.offset_at(1_782_907_200).0, 7200);
        // Summer time starts 2026-03-29 01:00 UTC.
        assert_eq!(stockholm.offset_at(1_774_746_000 - 1).0, 3600);
        assert_eq!(stockholm.offset_at(1_774_746_000).0, 7200);
        let new_york = zone("America/New_York").expect("America/New_York");
        assert_eq!(new_york.offset_at(1_768_478_400), (-18_000, "EST"));
        assert_eq!(zone("Asia/Kolkata").expect("Asia/Kolkata").offset_at(1_768_478_400).0, 19_800);
        assert!(zone("Not/AZone").is_none());
        assert!(system_zone_name().is_some());
    }
}
