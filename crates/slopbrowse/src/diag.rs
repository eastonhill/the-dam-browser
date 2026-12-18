//! Diagnostics that outlive a crash, and that can be read while the browser
//! runs.
//!
//! - A log file in the profile (`logs/slopbrowse.log`, rotated at
//!   [`MAX_LOG_BYTES`] into `.1` … `.3`) that the browser process writes:
//!   its own notes, the panics of any of its threads, and every line the
//!   renderer and media processes print on stderr (prefixed with which
//!   process said it). Before this, a sandboxed renderer's last words went to
//!   a console nobody had open, and a crashed tab said only "disconnected".
//! - The last lines of each child process, kept apart, so the page shown for
//!   a crashed tab (and its bug report) can say what the process said
//!   before it died.
//! - A numbered list of events (navigations, loads, crashes, panics, failed
//!   requests, …) that the debug server's `/events` hands out as they come.
//!
//! Every process installs [`install_panic_hook`]; only the browser process
//! calls [`init`] and so writes the file. A child's hook prints to stderr,
//! which the browser reads ([`capture_child_stderr`]) into the same log.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The log file is rotated when it grows past this.
const MAX_LOG_BYTES: u64 = 4 << 20;
/// Rotated files kept: `slopbrowse.log.1` (newest) … `.3`.
const KEEP_OLD: u32 = 3;
/// Lines kept in memory for `/log` and bug reports.
const RECENT_LINES: usize = 4000;
/// Lines kept per child process for its crash page.
const PER_PROCESS_LINES: usize = 80;
/// Events kept for `/events`.
const MAX_EVENTS: usize = 4000;
/// A single line longer than this is cut (a renderer dumping a page).
const MAX_LINE: usize = 4000;

struct Sink {
    file: Option<File>,
    path: Option<PathBuf>,
    written: u64,
    recent: VecDeque<String>,
    /// pid → (what the process is, its last lines, whether its stderr is still open).
    children: BTreeMap<u32, (&'static str, VecDeque<String>, bool)>,
}

static SINK: Mutex<Sink> = Mutex::new(Sink { file: None, path: None, written: 0, recent: VecDeque::new(), children: BTreeMap::new() });
/// Signalled when a child's stderr reaches its end.
static CHILD_CLOSED: Condvar = Condvar::new();

fn sink() -> std::sync::MutexGuard<'static, Sink> {
    SINK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { era * 400 + yoe + 1 } else { era * 400 + yoe }, m, d)
}

/// Milliseconds since 1970.
pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// `2026-12-10 11:10:52.123Z`: UTC, as in the bug reports' `time_utc`.
fn timestamp(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let (y, m, d) = civil(secs.div_euclid(86_400));
    let s = secs.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}.{:03}Z", s / 3600, s / 60 % 60, s % 60, ms % 1000)
}

/// Where the log file is (`logs/` in the profile), whether or not it exists.
pub fn log_path() -> Option<PathBuf> {
    crate::profile::directory().map(|d| d.join("logs").join("slopbrowse.log"))
}

/// Start the log file (browser process only). Rotates an old file that is
/// already too big, so each run starts below the limit.
pub fn init() {
    let Some(path) = log_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG_BYTES / 2) {
        rotate(&path);
    }
    let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) else { return };
    let written = file.metadata().map_or(0, |m| m.len());
    {
        let mut s = sink();
        s.file = Some(file);
        s.path = Some(path);
        s.written = written;
    }
    log(
        "browser",
        &format!(
            "---- start: {} (pid {}{}) ----",
            crate::build_info(),
            std::process::id(),
            if crate::profile::is_portable() { ", portable" } else { "" }
        ),
    );
}

/// `slopbrowse.log` → `.1` → `.2` …, the oldest dropped.
fn rotate(path: &std::path::Path) {
    let numbered = |n: u32| PathBuf::from(format!("{}.{n}", path.display()));
    let _ = std::fs::remove_file(numbered(KEEP_OLD));
    for n in (1..KEEP_OLD).rev() {
        let _ = std::fs::rename(numbered(n), numbered(n + 1));
    }
    let _ = std::fs::rename(path, numbered(1));
}

/// One line in the log: `time [source] message` (a message of several
/// lines is indented under the first).
pub fn log(source: &str, message: &str) {
    let mut message = message.trim_end();
    if message.len() > MAX_LINE {
        let mut cut = MAX_LINE;
        while !message.is_char_boundary(cut) {
            cut -= 1;
        }
        message = &message[..cut];
    }
    let line = format!("{} [{source}] {}", timestamp(now_ms()), message.replace('\n', "\n    "));
    let mut s = sink();
    let Sink { file, path, written, recent, .. } = &mut *s;
    if let Some(f) = file {
        if f.write_all(line.as_bytes()).and_then(|_| f.write_all(b"\n")).is_ok() {
            *written += line.len() as u64 + 1;
        }
        if *written > MAX_LOG_BYTES {
            if let Some(p) = path.clone() {
                *file = None;
                rotate(&p);
                *file = OpenOptions::new().create(true).append(true).open(&p).ok();
                *written = 0;
            }
        }
    }
    recent.push_back(line);
    while recent.len() > RECENT_LINES {
        recent.pop_front();
    }
}

/// The last `n` lines of the log (all processes), oldest first.
pub fn recent(n: usize) -> Vec<String> {
    let s = sink();
    s.recent.iter().skip(s.recent.len().saturating_sub(n)).cloned().collect()
}

/// Every thread's panic, with where it happened and a backtrace, goes to
/// stderr (a child's stderr is read into the browser's log) and to the log
/// and the event list. `role` names the process: "browser", "renderer",
/// "media".
pub fn install_panic_hook(role: &'static str) {
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let thread = thread.name().unwrap_or("unnamed");
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "(no message)".into());
        let place = info.location().map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column())).unwrap_or_default();
        let backtrace = std::backtrace::Backtrace::force_capture();
        let text = format!("PANIC in {role} pid {} thread '{thread}' at {place}: {payload}\n{backtrace}", std::process::id());
        // The child's stderr is the browser's way to see this; the browser's
        // own stderr is mostly unread, but a terminal may show it.
        eprintln!("{text}");
        if role == "browser" {
            log("browser", &text);
            event("panic", &[("process", role.into()), ("thread", thread.into()), ("at", place), ("message", payload)]);
        }
    }));
}

/// Read a child process's stderr, line by line, into the log (prefixed
/// `kind pid`) and into its own short list for [`last_lines`]. Runs until
/// the process closes its stderr (it exits).
pub fn capture_child_stderr(kind: &'static str, pid: u32, stderr: impl Read + Send + 'static) {
    sink().children.insert(pid, (kind, VecDeque::new(), true));
    let started = std::thread::Builder::new().name(format!("{kind}-stderr-{pid}")).spawn(move || {
        let source = format!("{kind} {pid}");
        let mut reader = BufReader::new(stderr);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf);
                    let line = line.trim_end_matches(['\r', '\n']);
                    log(&source, line);
                    let mut s = sink();
                    // Without a log file (the command-line modes) the
                    // child's lines go to our own stderr, so that the
                    // `SLOP_DEBUG_*` switches work out of process too.
                    if s.file.is_none() {
                        eprintln!("[{source}] {line}");
                    }
                    if let Some((_, lines, _)) = s.children.get_mut(&pid) {
                        lines.push_back(line.to_string());
                        while lines.len() > PER_PROCESS_LINES {
                            lines.pop_front();
                        }
                    }
                }
            }
        }
        let mut s = sink();
        if let Some(child) = s.children.get_mut(&pid) {
            child.2 = false;
        }
        drop(s);
        CHILD_CLOSED.notify_all();
    });
    if started.is_err() {
        if let Some(child) = sink().children.get_mut(&pid) {
            child.2 = false;
        }
    }
    // Forget long-gone processes so the map stays small.
    let mut s = sink();
    while s.children.len() > 64 {
        let Some(old) = s.children.iter().find(|(_, c)| !c.2).map(|(p, _)| *p) else { break };
        s.children.remove(&old);
    }
}

/// What a child process last printed, oldest first, after waiting up to
/// `wait` for it to finish printing (its stderr to close). Empty when the
/// browser was not reading it.
pub fn last_lines(pid: u32, wait: Duration) -> Vec<String> {
    let deadline = Instant::now() + wait;
    let mut s = sink();
    while s.children.get(&pid).is_some_and(|c| c.2) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        s = CHILD_CLOSED.wait_timeout(s, left).unwrap_or_else(|e| e.into_inner()).0;
    }
    s.children.get(&pid).map(|c| c.1.iter().cloned().collect()).unwrap_or_default()
}

/// How a process ended, in words: an exit code, or on Windows the
/// NTSTATUS a crash leaves (`0xC0000005` …), or on Unix the signal.
pub fn describe_exit(status: std::process::ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            let name = match signal {
                4 => "SIGILL",
                6 => "SIGABRT (abort, e.g. a panic while panicking or an allocation failure)",
                7 => "SIGBUS",
                8 => "SIGFPE",
                9 => "SIGKILL (killed, e.g. by the out-of-memory killer)",
                11 => "SIGSEGV (invalid memory access)",
                31 => "SIGSYS (a system call the sandbox forbids)",
                _ => "",
            };
            return format!("signal {signal} {name}").trim_end().to_string();
        }
    }
    match status.code() {
        Some(code) => describe_code(code),
        None => status.to_string(),
    }
}

fn describe_code(code: i32) -> String {
    let what = match code as u32 {
        0 => "exited normally",
        3 => "sandbox could not be enabled (sandlådan saknades; exited before receiving web data)",
        101 => "a Rust panic",
        0xC000_0005 => "access violation (invalid memory access)",
        0xC000_001D => "illegal instruction",
        0xC000_0017 | 0xC000_009A => "out of memory",
        0xC000_00FD => "stack overflow",
        0xC000_0094 => "integer division by zero",
        0xC000_0409 => "fail-fast: stack buffer overrun or abort() (a Rust abort, e.g. a panic in a panic or an allocation failure)",
        0xC000_0135 => "a DLL was not found",
        0xC000_0142 => "DLL initialisation failed",
        0xC000_013A => "stopped with Ctrl+C",
        0xC000_0374 => "heap corruption",
        0xC000_0602 => "fail-fast exception",
        0x4000_0015 => "abort()",
        1 => "exited with an error",
        _ => "",
    };
    let number = if code < 0 || code > 0xFFFF { format!("{:#010X}", code as u32) } else { code.to_string() };
    if what.is_empty() { format!("exit code {number}") } else { format!("exit code {number}: {what}") }
}

// ---------------------------------------------------------------------
// Events for `/events`.

struct Events {
    list: VecDeque<(u64, String)>,
    next: u64,
}

static EVENTS: Mutex<Events> = Mutex::new(Events { list: VecDeque::new(), next: 1 });
static EVENT_ADDED: Condvar = Condvar::new();

/// Sanitize a URL before writing it to `logs/slopbrowse.log` or `/events`:
/// strips credentials, OAuth tokens / codes / JWTs, and strips the ENTIRE
/// query/fragment of `about:passwords` so manual credentials can never leak.
pub fn redact_log_url(raw: &str) -> String {
    crate::bugreport::redact_url(raw)
}

/// Note an event: a JSON object `{"seq":…, "time":…, "kind":…, fields…}`
/// for `/events`, and a line in the log.
pub fn event(kind: &str, fields: &[(&str, String)]) {
    let ms = now_ms();
    let sanitized: Vec<(&str, String)> = fields
        .iter()
        .map(|(k, v)| {
            let clean = if matches!(*k, "url" | "referrer" | "location" | "from" | "to") {
                redact_log_url(v)
            } else {
                v.clone()
            };
            (*k, clean)
        })
        .collect();
    let mut line = String::new();
    for (k, v) in &sanitized {
        let _ = write!(line, " {k}={}", if v.contains(' ') || v.is_empty() { format!("{v:?}") } else { v.clone() });
    }
    log("event", &format!("{kind}{line}"));
    let mut e = EVENTS.lock().unwrap_or_else(|e| e.into_inner());
    let seq = e.next;
    e.next += 1;
    let mut obj = format!("{{\"seq\":{seq},\"time\":{},\"ms\":{ms},\"kind\":{}", json(&timestamp(ms)), json(kind));
    for (k, v) in &sanitized {
        let _ = write!(obj, ",{}:{}", json(k), json(v));
    }
    obj.push('}');
    e.list.push_back((seq, obj));
    while e.list.len() > MAX_EVENTS {
        e.list.pop_front();
    }
    drop(e);
    EVENT_ADDED.notify_all();
}

/// The events after `since` (their JSON objects), waiting up to `wait` for
/// one if there is none yet, and the number to ask from next time.
pub fn events_since(since: u64, wait: Duration) -> (Vec<String>, u64) {
    let deadline = Instant::now() + wait;
    let mut e = EVENTS.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let found: Vec<String> = e.list.iter().filter(|(s, _)| *s > since).map(|(_, o)| o.clone()).collect();
        let left = deadline.saturating_duration_since(Instant::now());
        if !found.is_empty() || left.is_zero() {
            return (found, e.next - 1);
        }
        e = EVENT_ADDED.wait_timeout(e, left).unwrap_or_else(|e| e.into_inner()).0;
    }
}

/// A JSON string literal.
pub fn json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_are_utc_with_milliseconds() {
        assert_eq!(timestamp(0), "1970-01-01 00:00:00.000Z");
        // 2026-12-10 11:10:52.123 UTC
        assert_eq!(timestamp(1_796_901_052_123), "2026-12-10 11:10:52.123Z");
    }

    #[test]
    fn crash_codes_are_named() {
        assert_eq!(describe_code(0xC000_0005u32 as i32), "exit code 0xC0000005: access violation (invalid memory access)");
        assert_eq!(describe_code(101), "exit code 101: a Rust panic");
        assert!(describe_code(3).contains("sandbox") && describe_code(3).contains("sandlådan"), "got: {}", describe_code(3));
        assert_eq!(describe_code(7), "exit code 7");
    }

    #[test]
    fn events_come_in_order_after_a_number() {
        let (_, start) = events_since(u64::MAX, Duration::ZERO);
        event("test_a", &[("url", "https://example.test/ a".into())]);
        event("test_b", &[]);
        let (found, next) = events_since(start, Duration::ZERO);
        let ours: Vec<&String> = found.iter().filter(|o| o.contains("\"test_")).collect();
        assert_eq!(ours.len(), 2);
        assert!(ours[0].contains("\"kind\":\"test_a\"") && ours[0].contains("\"url\":\"https://example.test/ a\""));
        assert!(next >= start + 2);
        // Nothing newer: an empty answer after the wait.
        let (none, _) = events_since(u64::MAX - 1, Duration::from_millis(10));
        assert!(none.is_empty());
    }

    #[test]
    fn child_lines_are_kept_until_its_stderr_ends() {
        let pid = 4_000_000_001;
        capture_child_stderr("renderer", pid, std::io::Cursor::new(b"first\r\nthread 'main' panicked at x.rs:1:1:\nboom\n".to_vec()));
        let lines = last_lines(pid, Duration::from_secs(5));
        assert_eq!(lines, ["first", "thread 'main' panicked at x.rs:1:1:", "boom"]);
        assert!(recent(50).iter().any(|l| l.contains("[renderer 4000000001] boom")));
    }

    #[test]
    fn event_redacts_passwords_and_oauth_tokens_in_urls() {
        let (_, start) = events_since(u64::MAX, Duration::ZERO);
        event(
            "navigate",
            &[(
                "url",
                "about:passwords?add_origin=https://accounts.google.com&add_user=me@gmail.com&add_pass=PLAINTEXT_PASS_999".into(),
            )],
        );
        event(
            "loaded",
            &[(
                "url",
                "https://mail.google.com/oauth/cb?code=OAUTH_CODE_123&scope=email#access_token=TOK_456&id_token=ID_789".into(),
            )],
        );
        let (found, _) = events_since(start, Duration::ZERO);
        let joined_events = found.join("\n");
        let joined_logs = recent(100).join("\n");
        for secret in ["PLAINTEXT_PASS_999", "OAUTH_CODE_123", "TOK_456", "ID_789", "add_origin"] {
            assert!(!joined_events.contains(secret), "event JSON leaked {secret}: {joined_events}");
            assert!(!joined_logs.contains(secret), "log ring leaked {secret}: {joined_logs}");
        }
        assert!(joined_events.contains("\"url\":\"about:passwords\""), "{joined_events}");
        assert!(joined_events.contains("code=[REDACTED]"), "{joined_events}");
        assert!(joined_events.contains("access_token=[REDACTED]"), "{joined_events}");
        assert!(joined_events.contains("id_token=[REDACTED]"), "{joined_events}");
    }
}
