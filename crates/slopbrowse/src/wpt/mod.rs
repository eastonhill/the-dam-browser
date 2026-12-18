//! A headless web-platform-tests runner: `slopbrowse --wpt <wpt-root> <path>...`.
//!
//! The parent process serves the checkout over HTTP (`server`), finds the
//! tests under the given paths (`discover`), and runs each in a child
//! process of its own (`slopbrowse --wpt-run ...`) with a hard timeout, so
//! a crash or hang costs one test. Children print one `WPT-RESULT {json}`
//! line. See docs/wpt.md.

pub mod json;
pub mod meta;
pub mod server;
pub mod ws_server;

use crate::{load, register_fonts, script, view, LoadOptions, Wait};
use json::{obj, str, Json};
use meta::{FileKind, Fuzzy};
use slop_gfx::{Canvas, FontLibrary};
use slop_net::Client;
use slop_url::Url;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// WPT's standard viewport.
const WIDTH: usize = 800;
const HEIGHT: usize = 600;
const TIMEOUT: Duration = Duration::from_secs(10);
const LONG_TIMEOUT: Duration = Duration::from_secs(30);
/// On top of a test's timeout, for loading and rendering, before the child is killed.
const HARD_TIMEOUT_EXTRA: Duration = Duration::from_secs(20);
const RESULT_PREFIX: &str = "WPT-RESULT ";
/// The base for resolving test-relative URLs during discovery.
const DISCOVERY_ORIGIN: &str = "http://wpt.invalid";

/// What kind of test a file is.
#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Testharness,
    /// References: URL path (from the root), `match` (not `mismatch`), fuzziness.
    Reftest(Vec<(String, bool, Fuzzy)>),
    /// Passes if the page loads without crashing.
    Crashtest,
}

impl Kind {
    fn name(&self) -> &'static str {
        match self {
            Kind::Testharness => "testharness",
            Kind::Reftest(_) => "reftest",
            Kind::Crashtest => "crashtest",
        }
    }
}

/// One test to run: a file, or one variant of it.
#[derive(Debug, Clone, PartialEq)]
pub struct TestCase {
    /// The file, relative to the WPT root, `/`-separated.
    pub path: String,
    /// What to load: the URL path from the root, with any variant.
    pub url: String,
    pub kind: Kind,
    pub timeout: Duration,
}

/// A test file this runner does not run, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct Skipped {
    pub path: String,
    pub reason: String,
}

/// The tests under `paths`, in path order, and the tests skipped.
/// `paths` are files or directories, relative to `root` or absolute.
pub fn discover(root: &Path, paths: &[String], filter: Option<&str>) -> Result<(Vec<TestCase>, Vec<Skipped>), String> {
    let mut files = Vec::new();
    for p in paths {
        let given = Path::new(p);
        let full = if given.is_absolute() { given.to_path_buf() } else if given.exists() && !root.join(given).exists() { std::env::current_dir().map_err(|e| e.to_string())?.join(given) } else { root.join(given) };
        let full = full.canonicalize().map_err(|e| format!("{p}: {e}"))?;
        let canon_root = root.canonicalize().map_err(|e| format!("{}: {e}", root.display()))?;
        if !full.starts_with(&canon_root) {
            return Err(format!("{p} is not inside {}", root.display()));
        }
        walk(&full, &mut files);
        for f in files.iter_mut() {
            if let Ok(rel) = f.strip_prefix(&canon_root) {
                *f = rel.to_path_buf();
            }
        }
    }
    let mut rels: Vec<String> = files.iter().map(|f| f.to_string_lossy().replace('\\', "/")).collect();
    rels.sort();
    rels.dedup();
    let read = |rel: &str| std::fs::read(root.join(rel)).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    Ok(classify(&rels, read, filter))
}

fn walk(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_file() {
        out.push(path.to_path_buf());
        return;
    }
    let Ok(entries) = std::fs::read_dir(path) else { return };
    for e in entries.flatten() {
        let name = e.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        walk(&e.path(), out);
    }
}

/// Resolve `href` against the URL path `base` (both from the WPT root):
/// the resulting path (percent-decoded) and the query and fragment, if any.
fn resolve(base: &str, href: &str) -> Option<String> {
    let base = Url::parse(&format!("{DISCOVERY_ORIGIN}{base}")).ok()?;
    let u = base.join(href).ok()?;
    if u.origin() != base.origin() {
        return None;
    }
    let path = String::from_utf8_lossy(&slop_url::percent_decode(u.path())).into_owned();
    Some(format!("{path}{}", u.search()))
}

/// The fuzziness for comparing against the reference at `ref_url`: a
/// `<meta name=fuzzy>` for that reference in the test, else an unprefixed
/// one in the test, else one in the reference, else none (exact).
pub fn fuzzy_for(test_url: &str, test: &meta::Meta, ref_url: &str, reference: Option<&meta::Meta>) -> Fuzzy {
    let named = |m: &meta::Meta, url: &str| m.fuzzy.iter().find(|(r, _)| r.as_deref().and_then(|r| resolve(url, r)).as_deref() == Some(ref_url)).map(|f| f.1);
    let plain = |m: &meta::Meta| m.fuzzy.iter().find(|(r, _)| r.is_none()).map(|f| f.1);
    named(test, test_url)
        .or_else(|| plain(test))
        .or_else(|| reference.and_then(|r| named(r, ref_url).or_else(|| plain(r))))
        .unwrap_or(Fuzzy::EXACT)
}

/// Sort files (relative paths) into tests and skipped tests. `read` gives
/// a file's contents (relative path → text).
pub fn classify(rels: &[String], read: impl Fn(&str) -> String, filter: Option<&str>) -> (Vec<TestCase>, Vec<Skipped>) {
    let mut tests = Vec::new();
    let mut skipped = Vec::new();
    let mut referenced: HashSet<String> = HashSet::new();
    let timeout = |long: bool| if long { LONG_TIMEOUT } else { TIMEOUT };
    for rel in rels {
        let url = format!("/{rel}");
        match meta::file_kind(rel) {
            FileKind::NotATest => {}
            FileKind::Unsupported(reason) => skipped.push(Skipped { path: rel.clone(), reason: reason.to_string() }),
            kind @ (FileKind::AnyJs | FileKind::WindowJs | FileKind::WorkerJs) => {
                let source = read(rel);
                let metadata = meta::script_metadata(&source);
                let long = metadata.iter().any(|(k, v)| k == "timeout" && v == "long");
                let mut variants: Vec<String> = metadata.iter().filter(|(k, _)| k == "variant").map(|(_, v)| v.clone()).collect();
                if variants.is_empty() {
                    variants.push(String::new());
                }
                let stem = url.strip_suffix(".js").unwrap_or(&url);
                let mut pages: Vec<String> = Vec::new();
                match kind {
                    FileKind::WindowJs => pages.push(format!("{stem}.html")),
                    FileKind::WorkerJs => pages.push(format!("{stem}.html")),
                    FileKind::AnyJs => {
                        if meta::any_runs_in_window(&metadata) {
                            pages.push(format!("{stem}.html"));
                        }
                        if meta::any_runs_in_worker(&metadata) {
                            pages.push(format!("{stem}.worker.html"));
                        }
                        if meta::any_runs_in_sharedworker(&metadata) {
                            pages.push(format!("{stem}.sharedworker.html"));
                        }
                    }
                    _ => unreachable!(),
                }
                if pages.is_empty() {
                    skipped.push(Skipped { path: rel.clone(), reason: "no supported global".into() });
                    continue;
                }
                for page in pages {
                    for v in &variants {
                        tests.push(TestCase { path: rel.clone(), url: format!("{page}{v}"), kind: Kind::Testharness, timeout: timeout(long) });
                    }
                }
            }
            FileKind::Document => {
                let source = read(rel);
                let m = meta::parse_meta(&source);
                let kind = if !m.references.is_empty() {
                    let mut refs = Vec::new();
                    for r in &m.references {
                        let Some(target) = resolve(&url, &r.href) else { continue };
                        let file = target.split(['?', '#']).next().unwrap_or("").trim_start_matches('/').to_string();
                        let ref_meta = meta::parse_meta(&read(&file));
                        refs.push((target.clone(), r.matching, fuzzy_for(&url, &m, &target, Some(&ref_meta))));
                        referenced.insert(file);
                    }
                    Kind::Reftest(refs)
                } else if m.testharness {
                    Kind::Testharness
                } else if meta::is_crashtest(rel) {
                    Kind::Crashtest
                } else {
                    // Support files, manual and visual tests.
                    continue;
                };
                let variants = if m.variants.is_empty() { vec![String::new()] } else { m.variants.clone() };
                for v in variants {
                    // A variant's query or fragment goes on its references
                    // too, as WPT's manifest has it.
                    let kind = match &kind {
                        Kind::Reftest(refs) if !v.is_empty() => Kind::Reftest(refs.iter().map(|(u, m, f)| (format!("{u}{v}"), *m, *f)).collect()),
                        k => k.clone(),
                    };
                    tests.push(TestCase { path: rel.clone(), url: format!("{url}{v}"), kind, timeout: timeout(m.long_timeout) });
                }
            }
        }
    }
    // References are not tests of their own, even when they have references.
    tests.retain(|t| !referenced.contains(&t.path));
    skipped.retain(|s| !referenced.contains(&s.path));
    if let Some(f) = filter {
        tests.retain(|t| t.url.contains(f));
        skipped.retain(|s| s.path.contains(f));
    }
    (tests, skipped)
}

/// The outcome of one test.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    /// PASS, FAIL, ERROR, TIMEOUT, CRASH or SKIP.
    pub status: String,
    pub message: Option<String>,
    /// testharness.js subtests: name, status, message.
    pub subtests: Vec<(String, String, Option<String>)>,
}

impl Outcome {
    fn new(status: &str, message: Option<String>) -> Outcome {
        Outcome { status: status.into(), message, subtests: Vec::new() }
    }

    pub fn subtests_passed(&self) -> usize {
        self.subtests.iter().filter(|s| s.1 == "PASS").count()
    }

    /// The test's score from 0 to 1: the share of subtests passed for
    /// testharness tests that have subtests, else 1 for a pass.
    pub fn score(&self) -> f64 {
        if self.subtests.is_empty() {
            (self.status == "PASS") as u8 as f64
        } else {
            self.subtests_passed() as f64 / self.subtests.len() as f64
        }
    }
}

/// Turn a child's `WPT-RESULT` JSON into an outcome. testharness.js
/// harness statuses become file statuses: OK is PASS when every subtest
/// passed, else FAIL; PRECONDITION_FAILED is FAIL.
pub fn parse_result(text: &str) -> Option<Outcome> {
    let v = json::parse(text)?;
    let status = v.get("status")?.as_str()?;
    let message = v.get("message").and_then(Json::as_str).map(str::to_string);
    let subtests: Vec<(String, String, Option<String>)> = v
        .get("subtests")
        .and_then(Json::as_array)
        .unwrap_or(&[])
        .iter()
        .filter_map(|s| Some((s.get("name")?.as_str()?.to_string(), s.get("status")?.as_str()?.to_string(), s.get("message").and_then(Json::as_str).map(str::to_string))))
        .collect();
    let status = match status {
        "OK" if subtests.iter().all(|s| s.1 == "PASS") => "PASS",
        "OK" | "PRECONDITION_FAILED" => "FAIL",
        "PASS" | "FAIL" | "ERROR" | "TIMEOUT" | "CRASH" => status,
        _ => "ERROR",
    };
    Some(Outcome { status: status.into(), message, subtests })
}

/// `--wpt <root> <path>... [--jobs N] [--json out.json] [--filter s]`, and the child modes.
pub fn main(args: &[String]) -> i32 {
    // Pages keep the hooks testdriver-vendor.js drives (`__dispatchUi`,
    // `__trustEvent`) on their windows; the processes this starts inherit it.
    // SAFETY: set first, before this process starts any thread.
    unsafe { std::env::set_var("SLOP_AUTOMATION", "1") };
    match args.first().map(String::as_str) {
        Some("--wpt-run") => child(&args[1..]),
        Some("--wpt-serve") => serve_only(&args[1..]),
        _ => run_suite(&args[1..]),
    }
}

/// `--wpt-serve <wpt-root> [port]`: just serve the checkout, to look at
/// tests with `--screenshot` or `--dump`.
fn serve_only(args: &[String]) -> i32 {
    let Some(root) = args.first() else {
        eprintln!("usage: slopbrowse --wpt-serve <wpt-root> [port]");
        return 2;
    };
    match server::start(Path::new(root), args.get(1).and_then(|p| p.parse().ok()).unwrap_or(8000)) {
        Ok(s) => {
            if s.tls_port != s.port {
                eprintln!(
                    "serving {root} at http://localhost:{}/ (alt port {}, tls/wss port {})",
                    s.port, s.port2, s.tls_port
                );
            } else {
                eprintln!("serving {root} at http://localhost:{}/ (alt port {})", s.port, s.port2);
            }
            loop {
                std::thread::park();
            }
        }
        Err(e) => {
            eprintln!("slopbrowse: {e}");
            1
        }
    }
}

const USAGE: &str = "usage: slopbrowse --wpt <wpt-root> <path-or-dir>... [--jobs N] [--json out.json] [--filter substring] [--save-fail-dir dir] [--wptserve]";

fn run_suite(args: &[String]) -> i32 {
    let mut positional = Vec::new();
    let mut jobs = std::thread::available_parallelism().map_or(2, |n| n.get() / 2).max(1);
    let mut json_out = None;
    let mut filter = None;
    let mut save_fail_dir: Option<PathBuf> = None;
    let mut real_server = false;
    let mut i = 0;
    while i < args.len() {
        let value = args.get(i + 1).cloned();
        match args[i].as_str() {
            "--jobs" | "-j" => {
                let Some(n) = value.and_then(|v| v.parse().ok()).filter(|&n: &usize| n > 0) else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                jobs = n;
                i += 1;
            }
            "--json" => {
                json_out = value;
                i += 1;
            }
            "--filter" => {
                filter = value;
                i += 1;
            }
            "--save-fail-dir" => {
                let Some(dir) = value else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                save_fail_dir = Some(PathBuf::from(dir));
                i += 1;
            }
            "--wptserve" => real_server = true,
            a if a.starts_with("--") => {
                eprintln!("unknown option {a}\n{USAGE}");
                return 2;
            }
            a => positional.push(a.to_string()),
        }
        i += 1;
    }
    if positional.len() < 2 {
        eprintln!("{USAGE}");
        return 2;
    }
    let root = PathBuf::from(&positional[0]);
    if !root.join("resources/testharness.js").is_file() {
        eprintln!("slopbrowse: {} does not look like a WPT checkout (no resources/testharness.js)", root.display());
        return 2;
    }
    let (tests, skipped) = match discover(&root, &positional[1..], filter.as_deref()) {
        Ok(found) => found,
        Err(e) => {
            eprintln!("slopbrowse: {e}");
            return 2;
        }
    };
    // Our own small server, or the checkout's `wpt serve` (Python handlers,
    // pipes, WebSockets, other host names) with our reporter and vendor.
    let mut _server = None;
    let mut _wptserve = None;
    let mut ca_cert_path: Option<PathBuf> = None;
    let origin = if real_server {
        match WptServe::start(&root) {
            Ok(s) => {
                let p = root.join("tools/certs/cacert.pem");
                if p.is_file() {
                    ca_cert_path = Some(p);
                }
                _wptserve = Some(s);
                WptServe::ORIGIN.to_string()
            }
            Err(e) => {
                eprintln!("slopbrowse: cannot start wpt serve: {e}");
                return 1;
            }
        }
    } else {
        match server::start(&root, 0) {
            Ok(s) => {
                let origin = format!("http://localhost:{}", s.port);
                ca_cert_path = s.ca_cert_path.clone();
                _server = Some(s);
                origin
            }
            Err(e) => {
                eprintln!("slopbrowse: cannot start the HTTP server: {e}");
                return 1;
            }
        }
    };
    eprintln!("{} tests ({} skipped), {jobs} jobs, serving {} at {origin}/", tests.len(), skipped.len(), root.display());

    let started = Instant::now();
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("slopbrowse"));
    let save_fail_ref = save_fail_dir.as_deref();
    let ca_cert_ref = ca_cert_path.as_deref();
    let queue: Mutex<VecDeque<usize>> = Mutex::new((0..tests.len()).collect());
    let results: Mutex<Vec<Option<(Outcome, Duration)>>> = Mutex::new(vec![None; tests.len()]);
    let done = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..jobs.min(tests.len()) {
            scope.spawn(|| loop {
                let Some(index) = queue.lock().unwrap().pop_front() else { break };
                let test = &tests[index];
                let t = Instant::now();
                let outcome = run_child(&exe, &origin, test, save_fail_ref, ca_cert_ref);
                let elapsed = t.elapsed();
                let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                let sub = if outcome.subtests.is_empty() { String::new() } else { format!(" ({}/{})", outcome.subtests_passed(), outcome.subtests.len()) };
                eprintln!("[{n}/{}] {:<7} {}{sub} {:.1}s", tests.len(), outcome.status, test.url, elapsed.as_secs_f64());
                results.lock().unwrap()[index] = Some((outcome, elapsed));
            });
        }
    });
    let results: Vec<(Outcome, Duration)> = results.into_inner().unwrap().into_iter().map(|r| r.unwrap_or_else(|| (Outcome::new("CRASH", Some("not run".into())), Duration::ZERO))).collect();

    let summary = Summary::new(&tests, &results, &skipped);
    print!("{}", summary.table());
    println!("{} tests in {:.0} s", tests.len(), started.elapsed().as_secs_f64());
    if let Some(out) = json_out {
        let report = report_json(&root, &tests, &results, &skipped, &summary);
        if let Err(e) = std::fs::write(&out, report.to_text()) {
            eprintln!("slopbrowse: {out}: {e}");
            return 1;
        }
        eprintln!("results written to {out}");
    }
    0
}

/// Address space a test's child process may use. A test that runs away
/// (an exponential `var()`, an endless allocation) fails on its own
/// instead of pulling the machine, and whatever runs the suite, into the
/// kernel's out-of-memory killer.
#[cfg(unix)]
const CHILD_MEMORY: u64 = 6 << 30;

#[cfg(not(unix))]
fn limit_memory(_cmd: &mut Command) {}

#[cfg(unix)]
fn limit_memory(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    #[repr(C)]
    struct RLimit {
        cur: u64,
        max: u64,
    }
    unsafe extern "C" {
        fn setrlimit(resource: i32, limit: *const RLimit) -> i32;
    }
    const RLIMIT_AS: i32 = 9;
    // SAFETY: runs in the forked child before exec; setrlimit is
    // async-signal-safe and touches nothing but the child's own limits.
    unsafe {
        cmd.pre_exec(|| {
            let limit = RLimit { cur: CHILD_MEMORY, max: CHILD_MEMORY };
            setrlimit(RLIMIT_AS, &limit);
            Ok(())
        });
    }
}

/// The checkout's own server, `wpt serve`, run with `localhost` as its
/// host name (so `www.localhost` and the other subdomains reach it) and
/// our `testharnessreport.js` and `testdriver-vendor.js` mounted over the
/// checkout's. Stopped (with its whole process group) when dropped.
struct WptServe {
    child: std::process::Child,
    dir: PathBuf,
}

impl WptServe {
    const ORIGIN: &'static str = "http://localhost:8000";

    fn start(root: &Path) -> Result<WptServe, String> {
        #[cfg(unix)]
        use std::os::unix::process::CommandExt;
        let root = &root.canonicalize().map_err(|e| format!("{}: {e}", root.display()))?;
        if std::net::TcpStream::connect("127.0.0.1:8000").is_ok() {
            return Err("port 8000 is taken (is another wpt serve running?)".into());
        }
        let dir = std::env::temp_dir().join(format!("slop-wptserve-{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).map_err(|e| format!("{name}: {e}"));
        write("testharnessreport.js", server::TESTHARNESSREPORT)?;
        write("testdriver-vendor.js", server::TESTDRIVER_VENDOR)?;
        write("config.json", r#"{"browser_host": "localhost", "alternate_hosts": {"alt": "127.0.0.1"}, "check_subdomains": false}"#)?;
        write("aliases.txt", &format!(
            "/resources/testharnessreport.js, {0}\n/resources/testdriver-vendor.js, {0}\n",
            dir.display()
        ))?;
        let log = std::fs::File::create(dir.join("serve.log")).map_err(|e| e.to_string())?;
        let mut cmd = Command::new(root.join("wpt"));
        cmd.current_dir(root)
            .args(["serve", "--no-h2", "--config"])
            .arg(dir.join("config.json"))
            .arg("--alias_file")
            .arg(dir.join("aliases.txt"))
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| e.to_string())?)
            .stderr(log);
        #[cfg(unix)]
        cmd.process_group(0);
        let child = cmd
            .spawn()
            .map_err(|e| format!("{}: {e}", root.join("wpt").display()))?;
        let mut serve = WptServe { child, dir: dir.clone() };
        let started = Instant::now();
        let client = Client::new();
        let probe = Url::parse(&format!("{}/resources/testharnessreport.js", Self::ORIGIN)).map_err(|e| format!("{e:?}"))?;
        while started.elapsed() < Duration::from_secs(120) {
            if let Ok(Some(status)) = serve.child.try_wait() {
                return Err(format!("it exited ({status}):\n{}", log_tail(&dir)));
            }
            if let Ok(r) = client.get(&probe) {
                if r.status == 200 && String::from_utf8_lossy(&r.body).contains("__wptResult") {
                    return Ok(serve);
                }
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        let tail = log_tail(&dir);
        serve.stop();
        Err(format!("it did not answer in time:\n{tail}"))
    }

    fn stop(&mut self) {
        // The process group: `wpt serve` runs each server in a process of its
        // own, and the child leads its group (`process_group(0)`). Signal it
        // with the system call itself, never the `kill` program: procps `kill`
        // reads `-<pgid>` without a `--` as `-1`, which signals every process
        // the user owns and ended the desktop session twice. The guard keeps
        // the argument from ever being 0, -1 or another bad group.
        #[cfg(unix)]
        {
            unsafe extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            const SIGTERM: i32 = 15;
            if let Ok(group) = i32::try_from(self.child.id()) {
                if group > 1 {
                    // SAFETY: kill(2) takes plain integers; -group names only the
                    // group this runner created.
                    unsafe { kill(-group, SIGTERM) };
                }
            }
        }
        #[cfg(not(unix))]
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The last lines `wpt serve` wrote, for an error message.
fn log_tail(dir: &Path) -> String {
    let log = std::fs::read_to_string(dir.join("serve.log")).unwrap_or_default();
    let lines: Vec<&str> = log.lines().collect();
    lines[lines.len().saturating_sub(10)..].join("\n")
}

impl Drop for WptServe {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Run one test in a child process, killing it when it overruns.
fn run_child(
    exe: &Path,
    origin: &str,
    test: &TestCase,
    save_fail_dir: Option<&Path>,
    ca_cert_path: Option<&Path>,
) -> Outcome {
    let mut cmd = Command::new(exe);
    cmd.arg("--wpt-run").arg(test.kind.name()).arg(format!("{origin}{}", test.url)).arg(test.timeout.as_millis().to_string());
    if let Kind::Reftest(refs) = &test.kind {
        for (url, matching, fuzzy) in refs {
            cmd.arg(if *matching { "match" } else { "mismatch" }).arg(format!("{origin}{url}")).arg(fuzzy.to_arg());
        }
    }
    if let Some(dir) = save_fail_dir {
        cmd.env("SLOP_WPT_SHOTS", dir);
    }
    if let Some(ca) = ca_cert_path {
        cmd.env("SLOP_WPT_CA_CERT", ca);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    limit_memory(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Outcome::new("CRASH", Some(format!("cannot start: {e}"))),
    };
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let err = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = stderr.read_to_end(&mut s);
        String::from_utf8_lossy(&s).into_owned()
    });
    let deadline = Instant::now() + test.timeout + HARD_TIMEOUT_EXTRA;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break None,
        }
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    let Some(status) = status else {
        if let Some(outcome) = stdout.lines().find_map(|l| l.strip_prefix(RESULT_PREFIX)).and_then(parse_result) {
            return outcome;
        }
        let tail: String = stderr.lines().filter(|l| !l.trim().is_empty()).last().unwrap_or("").chars().take(200).collect();
        let msg = if tail.is_empty() {
            format!("killed after {} s", (test.timeout + HARD_TIMEOUT_EXTRA).as_secs())
        } else {
            format!("killed after {} s: {tail}", (test.timeout + HARD_TIMEOUT_EXTRA).as_secs())
        };
        return Outcome::new("TIMEOUT", Some(msg));
    };
    if let Some(outcome) = stdout.lines().find_map(|l| l.strip_prefix(RESULT_PREFIX)).and_then(parse_result) {
        return outcome;
    }
    let tail: String = stderr.lines().filter(|l| !l.trim().is_empty()).last().unwrap_or("").chars().take(300).collect();
    Outcome::new("CRASH", Some(format!("{status}: {tail}")))
}

/// Results by directory.
pub struct Summary {
    /// Directory → counts.
    pub dirs: BTreeMap<String, Counts>,
    pub total: Counts,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Counts {
    pub tests: usize,
    pub pass: usize,
    pub fail: usize,
    pub error: usize,
    pub timeout: usize,
    pub crash: usize,
    pub skip: usize,
    pub subtests_passed: usize,
    pub subtests: usize,
    /// Sum of test scores (see `Outcome::score`).
    pub score: f64,
}

impl Counts {
    fn add(&mut self, o: &Outcome) {
        self.tests += 1;
        match o.status.as_str() {
            "PASS" => self.pass += 1,
            "FAIL" => self.fail += 1,
            "TIMEOUT" => self.timeout += 1,
            "CRASH" => self.crash += 1,
            _ => self.error += 1,
        }
        self.subtests_passed += o.subtests_passed();
        self.subtests += o.subtests.len();
        self.score += o.score();
    }
}

impl Summary {
    pub fn new(tests: &[TestCase], results: &[(Outcome, Duration)], skipped: &[Skipped]) -> Summary {
        let dir = |p: &str| p.rsplit_once('/').map_or(String::new(), |(d, _)| d.to_string());
        let mut dirs: BTreeMap<String, Counts> = BTreeMap::new();
        let mut total = Counts::default();
        for (t, (o, _)) in tests.iter().zip(results) {
            dirs.entry(dir(&t.path)).or_default().add(o);
            total.add(o);
        }
        for s in skipped {
            dirs.entry(dir(&s.path)).or_default().skip += 1;
            total.skip += 1;
        }
        Summary { dirs, total }
    }

    pub fn table(&self) -> String {
        let mut out = String::new();
        let width = self.dirs.keys().map(|d| d.len()).max().unwrap_or(5).max(5);
        out.push_str(&format!("\n{:<width$} {:>6} {:>6} {:>6} {:>6} {:>6} {:>6} {:>6} {:>15} {:>7}\n", "directory", "tests", "pass", "fail", "error", "tmout", "crash", "skip", "subtests", "score"));
        let row = |name: &str, c: &Counts| {
            let pct = if c.tests == 0 { 0.0 } else { 100.0 * c.score / c.tests as f64 };
            format!(
                "{name:<width$} {:>6} {:>6} {:>6} {:>6} {:>6} {:>6} {:>6} {:>15} {:>6.1}%\n",
                c.tests,
                c.pass,
                c.fail,
                c.error,
                c.timeout,
                c.crash,
                c.skip,
                format!("{}/{}", c.subtests_passed, c.subtests),
                pct
            )
        };
        for (d, c) in &self.dirs {
            out.push_str(&row(d, c));
        }
        out.push_str(&row("TOTAL", &self.total));
        out
    }
}

fn counts_json(c: &Counts) -> Json {
    let n = |v: usize| Json::Number(v as f64);
    obj(vec![
        ("tests", n(c.tests)),
        ("pass", n(c.pass)),
        ("fail", n(c.fail)),
        ("error", n(c.error)),
        ("timeout", n(c.timeout)),
        ("crash", n(c.crash)),
        ("skip", n(c.skip)),
        ("subtests_passed", n(c.subtests_passed)),
        ("subtests", n(c.subtests)),
        ("score", Json::Number((c.score * 1000.0).round() / 1000.0)),
    ])
}

fn report_json(root: &Path, tests: &[TestCase], results: &[(Outcome, Duration)], skipped: &[Skipped], summary: &Summary) -> Json {
    let opt = |m: &Option<String>| m.as_ref().map_or(Json::Null, |m| str(m.clone()));
    let mut list: Vec<Json> = tests
        .iter()
        .zip(results)
        .map(|(t, (o, d))| {
            let mut members = vec![
                ("path", str(t.path.clone())),
                ("url", str(t.url.clone())),
                ("kind", str(t.kind.name())),
                ("status", str(o.status.clone())),
                ("message", opt(&o.message)),
                ("duration_ms", Json::Number(d.as_millis() as f64)),
                ("score", Json::Number((o.score() * 1000.0).round() / 1000.0)),
            ];
            if t.kind == Kind::Testharness {
                members.push((
                    "subtests",
                    Json::Array(o.subtests.iter().map(|(name, status, message)| obj(vec![("name", str(name.clone())), ("status", str(status.clone())), ("message", opt(message))])).collect()),
                ));
            }
            obj(members)
        })
        .collect();
    list.extend(skipped.iter().map(|s| obj(vec![("path", str(s.path.clone())), ("url", str(format!("/{}", s.path))), ("kind", str("skipped")), ("status", str("SKIP")), ("message", str(s.reason.clone()))])));
    obj(vec![
        ("wpt_root", str(root.display().to_string())),
        ("summary", obj(vec![("total", counts_json(&summary.total)), ("directories", Json::Object(summary.dirs.iter().map(|(d, c)| (d.clone(), counts_json(c))).collect()))])),
        ("tests", Json::Array(list)),
    ])
}

// ---- The child process: one test ----

/// `--wpt-run <kind> <url> <timeout-ms> [match|mismatch <ref-url> <fuzzy>]...`
fn child(args: &[String]) -> i32 {
    let (Some(kind), Some(url), Some(timeout)) = (args.first(), args.get(1).and_then(|u| Url::parse(u).ok()), args.get(2).and_then(|t| t.parse().ok())) else {
        eprintln!("usage: slopbrowse --wpt-run <kind> <url> <timeout-ms> [match|mismatch <ref-url> <fuzzy>]...");
        return 2;
    };
    let timeout = Duration::from_millis(timeout);
    // A test's scripts may run as long as the test may: browsers do not cut
    // a page's scripts off, and big synchronous suites need the time.
    script::set_load_limit(timeout);
    // Audio contexts and media elements start without a gesture, as in browsers
    // under test, and play nothing aloud.
    crate::webaudio_js::AUTOPLAY_ALLOWED.store(true, std::sync::atomic::Ordering::Relaxed);
    crate::webaudio_js::QUIET.store(true, std::sync::atomic::Ordering::Relaxed);
    crate::media::set_autoplay_policy(crate::media::AutoplayPolicy::Allow);
    crate::media::SILENT.store(true, std::sync::atomic::Ordering::Relaxed);
    let client = Arc::new(Client::new());
    let result = match kind.as_str() {
        "testharness" => run_testharness(&client, &url, timeout),
        "reftest" => {
            let refs: Vec<(bool, Option<Url>, Option<Fuzzy>)> = args[3..].chunks(3).map(|c| (c[0] == "match", c.get(1).and_then(|u| Url::parse(u).ok()), c.get(2).and_then(|f| meta::parse_fuzzy(f)).map(|f| f.1))).collect();
            run_reftest(&client, &url, timeout, &refs)
        }
        "crashtest" => match render(&client, &url, timeout, "test-wait") {
            Ok(_) => obj(vec![("status", str("PASS"))]),
            Err(e) => obj(vec![("status", str("ERROR")), ("message", str(e))]),
        },
        other => obj(vec![("status", str("ERROR")), ("message", str(format!("unknown test kind {other}")))]),
    };
    println!("{RESULT_PREFIX}{}", result.to_text());
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let _ = std::io::Write::flush(&mut std::io::stderr());
    // Exit immediately so detached background pool threads cannot stall
    // Windows `ExitProcess` / loader-lock teardown or race with Unix `atexit`
    // GPU driver destructors after the result is flushed.
    #[cfg(windows)]
    {
        unsafe extern "system" {
            fn TerminateProcess(process: isize, exit_code: u32) -> i32;
        }
        // SAFETY: `-1` is the Windows pseudo-handle for the current process,
        // and stdout has just been flushed with the complete WPT-RESULT line.
        unsafe { TerminateProcess(-1isize, 0) };
    }
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn _exit(status: i32) -> !;
        }
        // SAFETY: stdout and stderr have been flushed with the complete WPT-RESULT line.
        unsafe { _exit(0) };
    }
    #[allow(unreachable_code)]
    std::process::exit(0);
}

fn run_testharness(client: &Arc<Client>, url: &Url, timeout: Duration) -> Json {
    const RESULT: &str = "window.__wptResult";
    let done: Arc<dyn Fn(&mut script::ScriptHost) -> bool + Send + Sync> = Arc::new(|h| h.eval_string(RESULT).is_some());
    let how = LoadOptions { reload: false, scripts: true, viewport: (WIDTH as f32, HEIGHT as f32), post: None, wait: Wait::Until(timeout, done), frames: false, window: false, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
    let loaded = match load(client, url, how) {
        Ok(l) => l,
        Err(e) => return obj(vec![("status", str("ERROR")), ("message", str(format!("load failed: {e}")))]),
    };
    let Some(mut host) = loaded.host else {
        return obj(vec![("status", str("ERROR")), ("message", str("the page ran no scripts"))]);
    };
    let mut result = host.eval_string(RESULT);
    if result.is_none() {
        // Out of time, or nothing left to run: let testharness.js report
        // what it has, as a harness timeout.
        host.eval_string("typeof timeout === 'function' && timeout()");
        host.run_until(Duration::from_secs(2), Duration::from_millis(100), &mut |h| h.eval_string(RESULT).is_some());
        result = host.eval_string(RESULT);
    }
    match result.and_then(|r| json::parse(&r)) {
        Some(r) => r,
        None => {
            let console: Vec<String> = host.take_console().into_iter().filter(|l| l.starts_with('✖')).take(3).collect();
            let message = if console.is_empty() { "testharness.js reported no results".to_string() } else { console.join(" | ") };
            obj(vec![("status", str("ERROR")), ("message", str(message))])
        }
    }
}

/// Load and paint a page at 800×600 without browser chrome, once the root
/// element has lost the `wait_class` class (`reftest-wait`, `test-wait`).
fn render(client: &Arc<Client>, url: &Url, timeout: Duration, wait_class: &'static str) -> Result<Canvas, String> {
    // The first time the root has the class, tell the page it has rendered.
    let check = format!(
        "(function () {{ var e = document.documentElement; if (!e || !e.classList.contains('{wait_class}')) return 'done';
           if (!window.__wptRendered) {{ window.__wptRendered = true; e.dispatchEvent(new Event('TestRendered', {{ bubbles: true }})); }}
           return e.classList.contains('{wait_class}') ? null : 'done'; }})()"
    );
    let done: Arc<dyn Fn(&mut script::ScriptHost) -> bool + Send + Sync> = Arc::new(move |h| h.eval_string(&check).is_some());
    let how = LoadOptions { reload: false, scripts: true, viewport: (WIDTH as f32, HEIGHT as f32), post: None, wait: Wait::Until(timeout, done), frames: true, window: false, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
    let loaded = load(client, url, how)?;
    // Painted as scripts left it: the page and its elements scrolled.
    let (mut scroll, mut scroll_y) = loaded.host.as_ref().map(|h| h.scroll_state()).unwrap_or_default();
    // The page's own entry carries its y too, for what layout places
    // against the scrolled viewport (anchor positioning).
    scroll.entry(slop_html::Document::ROOT).or_default().y = scroll_y;
    let page = loaded.page;
    let mut fonts = FontLibrary::new();
    register_fonts(&mut fonts, &page);
    let mut layout = page.render_scrolled(&mut fonts, WIDTH as f32, HEIGHT as f32, 1.0, None, &scroll);
    if page.apply_initial_scroll(&layout, Some(url), WIDTH as f32, HEIGHT as f32, &mut scroll, &mut scroll_y) {
        scroll.entry(slop_html::Document::ROOT).or_default().y = scroll_y;
        layout = page.render_scrolled(&mut fonts, WIDTH as f32, HEIGHT as f32, 1.0, None, &scroll);
    }
    let mut canvas = Canvas::new(WIDTH, HEIGHT);
    let pictures = view::PageImages { styles: layout.styles.as_ref(), ..page.pictures() };
    view::paint_viewport(&mut canvas, &mut fonts, &layout, &pictures, &mut view::ScaledImages::default(), scroll_y, 1.0, 0);
    Ok(canvas)
}

/// How two renderings differ: the largest difference in any colour
/// channel, and how many pixels differ at all.
pub fn compare(a: &[u32], b: &[u32]) -> (u32, u32) {
    let (mut max, mut pixels) = (0u32, 0u32);
    for (&x, &y) in a.iter().zip(b) {
        if x & 0xFFFFFF == y & 0xFFFFFF {
            continue;
        }
        pixels += 1;
        for shift in [0, 8, 16] {
            let d = ((x >> shift) & 0xFF).abs_diff((y >> shift) & 0xFF);
            max = max.max(d);
        }
    }
    (max, pixels + a.len().abs_diff(b.len()) as u32)
}

/// Whether a reftest passes, from each reference's (match?, equal?): any
/// `match` reference must be equal (if there are any), and no `mismatch` one.
pub fn reftest_passes(results: &[(bool, bool)]) -> bool {
    let matches: Vec<bool> = results.iter().filter(|r| r.0).map(|r| r.1).collect();
    (matches.is_empty() || matches.contains(&true)) && results.iter().filter(|r| !r.0).all(|r| !r.1)
}

/// Build a 3-panel comparison image: `[test | reference | amplified diff]`.
/// Identical pixels are dimmed in the diff panel; differing pixels are
/// highlighted in bright magenta/red scaled by max channel delta.
pub fn diff_canvas(test: &Canvas, reference: &Canvas) -> Canvas {
    let w = test.width.max(reference.width);
    let h = test.height.max(reference.height);
    let gap = 2usize;
    let out_w = w * 3 + gap * 2;
    let mut out = Canvas::new(out_w, h);
    let sep = slop_gfx::rgb(120, 120, 120);
    for y in 0..h {
        for x in 0..w {
            let tp = if x < test.width && y < test.height { test.pixels[y * test.width + x] } else { 0 };
            let rp = if x < reference.width && y < reference.height { reference.pixels[y * reference.width + x] } else { 0 };
            out.pixels[y * out_w + x] = tp;
            out.pixels[y * out_w + w + gap + x] = rp;
            let dp = if (tp & 0xFFFFFF) == (rp & 0xFFFFFF) {
                // Dimmed grayscale copy of test pixel for spatial context.
                let r = ((tp >> 16) & 0xFF) as u32;
                let g = ((tp >> 8) & 0xFF) as u32;
                let b = (tp & 0xFF) as u32;
                let luma = ((r * 30 + g * 59 + b * 11) / 100) / 3 + 170;
                slop_gfx::rgb(luma as u8, luma as u8, luma as u8)
            } else {
                let dr = ((tp >> 16) & 0xFF).abs_diff((rp >> 16) & 0xFF);
                let dg = ((tp >> 8) & 0xFF).abs_diff((rp >> 8) & 0xFF);
                let db = (tp & 0xFF).abs_diff(rp & 0xFF);
                let mag = dr.max(dg).max(db);
                // Bright red for strong differences, vivid magenta for subtle 1-4 channel deltas.
                let green = if mag <= 8 { 40 } else { 0 };
                let blue = if mag <= 8 { 220 } else { (255u32.saturating_sub(mag)).min(160) as u8 };
                slop_gfx::rgb(255, green, blue)
            };
            out.pixels[y * out_w + (w + gap) * 2 + x] = dp;
        }
        for gx in 0..gap {
            out.pixels[y * out_w + w + gx] = sep;
            out.pixels[y * out_w + w * 2 + gap + gx] = sep;
        }
    }
    out
}

fn run_reftest(client: &Arc<Client>, url: &Url, timeout: Duration, refs: &[(bool, Option<Url>, Option<Fuzzy>)]) -> Json {
    let shots = std::env::var_os("SLOP_WPT_SHOTS").map(PathBuf::from);
    let name = |u: &Url| u.path().trim_start_matches('/').replace(['/', '?', '#'], "_");
    let test = match render(client, url, timeout, "reftest-wait") {
        Ok(c) => c,
        Err(e) => return obj(vec![("status", str("ERROR")), ("message", str(format!("test: {e}")))]),
    };
    let mut verdicts = Vec::new();
    let mut notes = Vec::new();
    for (matching, ref_url, fuzzy) in refs {
        let (Some(ref_url), Some(fuzzy)) = (ref_url, fuzzy) else {
            return obj(vec![("status", str("ERROR")), ("message", str("bad reference arguments"))]);
        };
        let reference = match render(client, ref_url, timeout, "reftest-wait") {
            Ok(c) => c,
            Err(e) => return obj(vec![("status", str("ERROR")), ("message", str(format!("{ref_url}: {e}")))]),
        };
        let (max, pixels) = compare(&test.pixels, &reference.pixels);
        let equal = fuzzy.allows(max, pixels);
        verdicts.push((*matching, equal));
        if equal != *matching || pixels > 0 {
            notes.push(format!("{} {}: {pixels} pixels differ, max channel difference {max} (allowed {})", if *matching { "==" } else { "!=" }, ref_url.path(), fuzzy.to_arg()));
        }
        if let Some(dir) = shots.as_ref().filter(|_| equal != *matching) {
            let _ = std::fs::create_dir_all(dir);
            let test_name = name(url);
            let _ = std::fs::write(dir.join(format!("{test_name}.png")), test.to_png());
            let _ = std::fs::write(dir.join(format!("{}.png", name(ref_url))), reference.to_png());
            let diff = diff_canvas(&test, &reference);
            let _ = std::fs::write(dir.join(format!("{test_name}_diff.png")), diff.to_png());
        }
    }
    let pass = reftest_passes(&verdicts);
    let mut members = vec![("status", str(if pass { "PASS" } else { "FAIL" }))];
    if !notes.is_empty() {
        members.push(("message", str(notes.join("; "))));
    }
    obj(members)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harness_results_become_outcomes() {
        let ok = r#"{"status":"OK","message":null,"subtests":[{"name":"a","status":"PASS","message":null},{"name":"b","status":"PASS","message":null}]}"#;
        let o = parse_result(ok).unwrap();
        assert_eq!(o.status, "PASS");
        assert_eq!(o.subtests_passed(), 2);
        assert_eq!(o.score(), 1.0);
        let mixed = r#"{"status":"OK","message":null,"subtests":[{"name":"a","status":"PASS","message":null},{"name":"b","status":"FAIL","message":"assert_equals: expected 1 but got 2"}]}"#;
        let o = parse_result(mixed).unwrap();
        assert_eq!(o.status, "FAIL");
        assert_eq!(o.subtests[1].2.as_deref(), Some("assert_equals: expected 1 but got 2"));
        assert_eq!(o.score(), 0.5);
        let timeout = r#"{"status":"TIMEOUT","message":null,"subtests":[{"name":"a","status":"TIMEOUT","message":"Test timed out"}]}"#;
        assert_eq!(parse_result(timeout).unwrap().status, "TIMEOUT");
        assert_eq!(parse_result(r#"{"status":"ERROR","message":"ReferenceError: x"}"#).unwrap().status, "ERROR");
        assert_eq!(parse_result(r#"{"status":"PRECONDITION_FAILED","subtests":[]}"#).unwrap().status, "FAIL");
        let reftest = parse_result(r#"{"status":"PASS"}"#).unwrap();
        assert_eq!((reftest.status.as_str(), reftest.score()), ("PASS", 1.0));
        assert_eq!(parse_result("not json"), None);
    }

    #[test]
    fn reftest_verdicts() {
        assert!(reftest_passes(&[(true, true)]));
        assert!(!reftest_passes(&[(true, false)]));
        assert!(reftest_passes(&[(true, false), (true, true)]), "one match reference is enough");
        assert!(reftest_passes(&[(false, false)]));
        assert!(!reftest_passes(&[(true, true), (false, true)]), "every mismatch must differ");
        assert_eq!(compare(&[0xFFFFFF, 0x000000, 0x102030], &[0xFFFFFF, 0x000005, 0x102030]), (5, 1));
        assert_eq!(compare(&[0xFF00FF00], &[0x0000FF00]), (0, 0), "alpha byte ignored");
    }

    #[test]
    fn diff_canvas_builds_three_panels() {
        let mut a = Canvas::new(4, 3);
        let mut b = Canvas::new(4, 3);
        a.pixels.fill(slop_gfx::rgb(255, 255, 255));
        b.pixels.fill(slop_gfx::rgb(255, 255, 255));
        b.pixels[0] = slop_gfx::rgb(0, 0, 0);
        let d = diff_canvas(&a, &b);
        assert_eq!((d.width, d.height), (4 * 3 + 4, 3));
        // Differing pixel at (0,0) in panel 3 has full red channel (255).
        let diff_px = d.pixels[(4 + 2) * 2];
        assert_eq!((diff_px >> 16) & 0xFF, 255);
        // Identical pixel at (1,0) in panel 3 is dimmed grayscale (R == G == B).
        let same_px = d.pixels[(4 + 2) * 2 + 1];
        assert_eq!((same_px >> 16) & 0xFF, (same_px >> 8) & 0xFF);
        assert_eq!((same_px >> 8) & 0xFF, same_px & 0xFF);
    }

    #[test]
    fn discovery_classifies_files() {
        let files: BTreeMap<&str, &str> = [
            ("css/x/a-001.html", "<link rel=match href=reference/a-ref.html><meta name=fuzzy content='0-3;0-50'>"),
            ("css/x/b-001.html", "<link rel=mismatch href=b-notref.html>"),
            ("css/x/chain.html", "<link rel=match href=chain-target.html>"),
            ("css/x/chain-target.html", "<link rel=match href=reference/a-ref.html>"),
            ("css/x/reference/a-ref.html", "<p>ref"),
            ("css/x/b-notref.html", "<p>notref"),
            ("css/x/fz-test.html", "<link rel=match href=fz-ref.html>"),
            ("css/x/fz-ref.html", "<meta name=fuzzy content='1;2'>"),
            ("dom/y/th.html", "<script src=/resources/testharness.js></script><meta name=variant content='?a'><meta name=variant content='?b'>"),
            ("dom/y/support.html", "<p>no test here"),
            ("dom/y/t.any.js", "// META: timeout=long\ntest(() => {});"),
            ("dom/y/w.any.js", "// META: global=worker\n"),
            ("dom/y/sw.any.js", "// META: global=serviceworker\n"),
            ("dom/y/t.window.js", "test(() => {});"),
            ("dom/y/t.worker.js", ""),
            ("dom/y/crashtests/c.html", "<p>"),
            ("dom/y/s.https.html", "<script src=/resources/testharness.js></script>"),
            ("dom/y/resources/r.html", "<script src=/resources/testharness.js></script>"),
        ]
        .into_iter()
        .collect();
        let rels: Vec<String> = files.keys().map(|k| k.to_string()).collect();
        let (tests, skipped) = classify(&rels, |p| files.get(p).unwrap_or(&"").to_string(), None);
        let urls: Vec<&str> = tests.iter().map(|t| t.url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "/css/x/a-001.html",
                "/css/x/b-001.html",
                "/css/x/chain.html",
                "/css/x/fz-test.html",
                "/dom/y/crashtests/c.html",
                "/dom/y/t.any.html",
                "/dom/y/t.any.worker.html",
                "/dom/y/t.window.html",
                "/dom/y/t.worker.html",
                "/dom/y/th.html?a",
                "/dom/y/th.html?b",
                "/dom/y/w.any.worker.html",
                "/dom/y/w.any.sharedworker.html",
            ]
        );
        assert_eq!(tests[0].kind, Kind::Reftest(vec![("/css/x/reference/a-ref.html".into(), true, Fuzzy { max_difference: (0, 3), total_pixels: (0, 50) })]));
        assert_eq!(tests[1].kind, Kind::Reftest(vec![("/css/x/b-notref.html".into(), false, Fuzzy::EXACT)]));
        assert_eq!(tests[3].kind, Kind::Reftest(vec![("/css/x/fz-ref.html".into(), true, Fuzzy { max_difference: (1, 1), total_pixels: (2, 2) })]));
        assert_eq!(tests[4].kind, Kind::Crashtest);
        assert_eq!(tests[5].timeout, LONG_TIMEOUT);
        assert_eq!(tests[6].timeout, LONG_TIMEOUT);
        assert_eq!(tests[9].kind, Kind::Testharness);
        let skipped: Vec<&str> = skipped.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(skipped, vec!["dom/y/s.https.html", "dom/y/sw.any.js"]);
        let (tests, _) = classify(&rels, |p| files.get(p).unwrap_or(&"").to_string(), Some("th.html"));
        assert_eq!(tests.len(), 2);
    }

    #[test]
    fn fuzzy_for_a_named_reference() {
        let test = meta::parse_meta("<meta name=fuzzy content='a-ref.html:5;6'><meta name=fuzzy content='1;1'>");
        assert_eq!(fuzzy_for("/d/t.html", &test, "/d/a-ref.html", None), Fuzzy { max_difference: (5, 5), total_pixels: (6, 6) });
        assert_eq!(fuzzy_for("/d/t.html", &test, "/d/b-ref.html", None), Fuzzy { max_difference: (1, 1), total_pixels: (1, 1) });
        assert_eq!(fuzzy_for("/d/t.html", &meta::Meta::default(), "/d/b-ref.html", None), Fuzzy::EXACT);
    }

    #[test]
    fn summary_counts_by_directory() {
        let t = |p: &str| TestCase { path: p.into(), url: format!("/{p}"), kind: Kind::Testharness, timeout: TIMEOUT };
        let tests = vec![t("a/x.html"), t("a/y.html"), t("b/z.html")];
        let results = vec![
            (parse_result(r#"{"status":"OK","subtests":[{"name":"1","status":"PASS"},{"name":"2","status":"FAIL"}]}"#).unwrap(), Duration::ZERO),
            (Outcome::new("CRASH", None), Duration::ZERO),
            (Outcome::new("PASS", None), Duration::ZERO),
        ];
        let s = Summary::new(&tests, &results, &[Skipped { path: "a/w.https.html".into(), reason: "https".into() }]);
        let a = &s.dirs["a"];
        assert_eq!((a.tests, a.fail, a.crash, a.skip, a.subtests_passed, a.subtests), (2, 1, 1, 1, 1, 2));
        assert_eq!(s.total.score, 1.5);
        assert!(s.table().contains("TOTAL"));
        let report = report_json(Path::new("/wpt"), &tests, &results, &[], &s);
        let parsed = json::parse(&report.to_text()).unwrap();
        assert_eq!(parsed.get("tests").and_then(Json::as_array).map(|a| a.len()), Some(3));
    }
}
