//! Dedicated workers (HTML 10.2): a thread with a script engine of its own.
//!
//! A worker shares nothing with the page that made it. Its thread builds a
//! [`ScriptHost`] over an empty document (the prelude then turns the global
//! into a `DedicatedWorkerGlobalScope`, see `__workerInit`), runs the
//! worker's script, and then serves its timers and the messages the page
//! posts. Messages cross as text (JSON in the prelude's wire form) with
//! the bytes of their ArrayBuffers beside it, and the blocks of their
//! SharedArrayBuffers: a worker is in its page's agent cluster (HTML
//! 8.1.2), so those are shared, not copied, and both threads see each
//! other's writes.

use crate::script::ScriptHost;
use slop_net::Client;
use slop_url::Url;
use std::sync::{Arc, Condvar, Mutex};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

/// Most workers a page may have running.
pub const MAX_WORKERS: usize = 64;
/// The stack of a worker's thread: 32 MiB supports 1500 levels of JS parser /
/// compiler recursion while keeping virtual address space bounded when pages
/// spawn dozens of workers (e.g. 26+ OffscreenCanvas workers or 50 sequential
/// workers under a 6 GiB `RLIMIT_AS`).
const STACK: usize = 32 << 20;
/// Maximum time `Handle::drop` waits for a terminated worker thread to exit
/// cleanly so teardown cannot hang if a worker is blocked on a slow network call.
const SHUTDOWN_WAIT: Duration = Duration::from_millis(250);

/// A SharedArrayBuffer on its way to another agent: its block, and its
/// fixed length (`None` for a growable one).
pub struct Shared(pub Arc<slop_js::slop_shmem::SharedMemory>, pub Option<usize>);

/// To a worker from its page.
pub enum ToWorker {
    Message(String, Vec<Vec<u8>>, Vec<Shared>),
    Terminate,
}

/// An error reported from a worker to its parent `Worker` / `SharedWorker`.
/// When `is_error_event` is true, the parent dispatches a cancelable
/// `ErrorEvent` (and bubbles to the parent global if uncanceled); when false
/// (network/fetch/module-parse failure), the parent dispatches a plain `Event('error')`.
pub struct WorkerError {
    pub message: String,
    pub filename: String,
    pub lineno: u32,
    pub colno: u32,
    pub is_error_event: bool,
}

impl WorkerError {
    pub fn fetch_error(message: String) -> Self {
        Self { message, filename: String::new(), lineno: 0, colno: 0, is_error_event: false }
    }
}

/// From a worker to its page.
pub enum FromWorker {
    Message(String, Vec<Vec<u8>>, Vec<Shared>),
    /// An error the worker's script did not catch (or a fetch/parse failure).
    Error(WorkerError),
    /// What the worker printed.
    Console(Vec<String>),
    /// The worker is gone (`close()`, or its script could not be loaded).
    Closed,
}

/// The page's end of a worker.
pub struct Handle {
    pub to: Sender<ToWorker>,
    pub from: Receiver<FromWorker>,
    /// The worker has work in hand or timers pending: its page looks for
    /// messages often while this is set, and now and then otherwise.
    pub active: Arc<AtomicBool>,
    /// Messages on their way to the page.
    pub outbox: Arc<AtomicUsize>,
    /// Set by `terminate()` / `Drop` even before the worker thread has built
    /// its JS runtime, so a worker terminated mid-fetch never starts running.
    pub terminated: Arc<AtomicBool>,
    /// The worker's script interrupt flag, once its runtime exists: set
    /// when the worker is terminated, so a script that is running (or
    /// blocked in `Atomics.wait`) stops (HTML 10.2.4, "terminate a worker").
    pub interrupt: Arc<std::sync::OnceLock<Arc<AtomicBool>>>,
    /// Set to `true` and notified once the worker thread has finished all
    /// teardown (including `ScriptHost` and any GPU resources).
    done: Arc<(Mutex<bool>, Condvar)>,
}

impl Handle {
    /// Ask the worker thread to stop without blocking; `Drop` then waits
    /// briefly for completion. Calling this on every worker before dropping
    /// a map lets all workers shut down in parallel.
    pub fn signal_terminate(&self) {
        self.terminated.store(true, Ordering::SeqCst);
        let _ = self.to.send(ToWorker::Terminate);
        if let Some(flag) = self.interrupt.get() {
            flag.store(true, Ordering::SeqCst);
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.signal_terminate();
        let (lock, cvar) = &*self.done;
        let deadline = Instant::now() + SHUTDOWN_WAIT;
        let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*finished {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let (guard, res) = cvar.wait_timeout(finished, rem).unwrap_or_else(|e| e.into_inner());
            finished = guard;
            if res.timed_out() {
                break;
            }
        }
    }
}

/// The worker's end: how it reaches its page.
pub struct Parent {
    pub to: Sender<FromWorker>,
    pub outbox: Arc<AtomicUsize>,
}

impl Parent {
    pub fn send(&self, message: FromWorker) {
        self.outbox.fetch_add(1, Ordering::SeqCst);
        if self.to.send(message).is_err() {
            self.outbox.fetch_sub(1, Ordering::SeqCst);
        } else {
            crate::multiprocess::notify_script_wake();
        }
    }
}

/// What a worker runs.
pub struct Script {
    /// The script's address: where it is fetched from (unless `text` is
    /// given, as for a `blob:` URL) and what its relative URLs resolve against.
    pub url: String,
    pub text: Option<String>,
    pub name: String,
    pub module: bool,
    /// Dedicated worker (`false`) vs shared worker (`true`).
    pub shared: bool,
    /// The page's agent cluster is cross-origin isolated, and so is the
    /// worker (HTML 10.2.4, "run a worker").
    pub isolated: bool,
    /// Inherited CSP (used for `blob:` / `data:` workers; HTTP/HTTPS workers
    /// parse their own response headers).
    pub csp: crate::csp::Csp,
}

/// Start a worker for a page at `page` with this network client.
pub fn spawn(script: Script, page: Url, client: Arc<Client>) -> Option<Handle> {
    let (to, inbox) = mpsc::channel();
    let (out, from) = mpsc::channel();
    let active = Arc::new(AtomicBool::new(true));
    let outbox = Arc::new(AtomicUsize::new(0));
    let parent = Parent { to: out, outbox: outbox.clone() };
    let busy = active.clone();
    let terminated = Arc::new(AtomicBool::new(false));
    let term_flag = terminated.clone();
    let interrupt = Arc::new(std::sync::OnceLock::new());
    let flag = interrupt.clone();
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let done_tx = done.clone();
    std::thread::Builder::new()
        .name("worker".into())
        .stack_size(STACK)
        .spawn(move || {
            struct DoneGuard(Arc<(Mutex<bool>, Condvar)>);
            impl Drop for DoneGuard {
                fn drop(&mut self) {
                    crate::canvas_gpu::shutdown_thread();
                    let (lock, cvar) = &*self.0;
                    *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    cvar.notify_all();
                }
            }
            let _done = DoneGuard(done_tx);
            // Workers cannot zero-copy export 2D FBOs to the window compositor
            // and always read back CPU pixels (`transferToImageBitmap` /
            // `postMessage`); keeping 2D OffscreenCanvas on CPU avoids spinning
            // up dozens of concurrent headless EGL/GL contexts and driver
            // mutex contention / teardown races.
            crate::canvas_gpu::disable_on_current_thread();
            run(script, page, client, inbox, &term_flag, &flag, &parent, &busy);
            busy.store(false, Ordering::SeqCst);
            parent.send(FromWorker::Closed);
        })
        .ok()?;
    Some(Handle { to, from, active, outbox, terminated, interrupt, done })
}

fn run(script: Script, page: Url, client: Arc<Client>, inbox: Receiver<ToWorker>, terminated: &AtomicBool, interrupt: &std::sync::OnceLock<Arc<AtomicBool>>, parent: &Parent, active: &AtomicBool) {
    if terminated.load(Ordering::SeqCst) {
        return;
    }
    // The worker's location is its script's final (post-redirect) response URL;
    // a blob: or data: script keeps its page's base so its requests are made as the page.
    let address = Url::parse(&script.url).ok();
    let mut location = address.clone().filter(|u| matches!(u.scheme(), "http" | "https" | "file" | "data")).unwrap_or_else(|| page.clone());
    // The worker's embedder policy (HTML 10.2.4, "run a worker", and
    // "initialize a worker global scope's policy container"): a fetched
    // script's own COEP header, a blob: script's owner's, and none for a
    // data: script (an opaque origin with a new policy container). It must
    // allow cross-origin isolation for the worker to be isolated.
    let mut isolated = script.isolated && !script.url.trim_start().get(..5).is_some_and(|s| s.eq_ignore_ascii_case("data:"));
    let mut worker_csp = script.csp;
    let text = match (script.text, address) {
        (Some(text), _) => text,
        (None, Some(address)) => {
            // An HTTP/HTTPS page cannot spawn a `file:` worker.
            if matches!(page.scheme(), "http" | "https") && address.scheme() == "file" {
                return parent.send(FromWorker::Error(WorkerError::fetch_error(format!(
                    "The worker script at {address} is not allowed from {page}"
                ))));
            }
            let dest_hdr = if script.shared { "sharedworker" } else { "worker" };
            let opts = slop_net::RequestOptions::default()
                .with_referrer(&page)
                .with_destination(slop_net::Destination::Script);
            let req = slop_net::Request::get(&address)
                .with_header("Sec-Fetch-Dest", dest_hdr)
                .with_header("Sec-Fetch-Mode", "same-origin")
                .with_options(opts);
            match client.request(&req) {
                Ok(r) if r.is_success() => {
                    if matches!(address.scheme(), "http" | "https") {
                        isolated &= !matches!(crate::csp::Coep::from_headers(&r.headers), crate::csp::Coep::UnsafeNone);
                        worker_csp = crate::csp::Csp::from_headers(&r.headers);
                    }
                    // HTML §10.2.4: WorkerGlobalScope's url is the response's URL
                    // (the final URL after redirects), preserving the request fragment
                    // if the redirect target had none.
                    if matches!(r.url.scheme(), "http" | "https" | "file") {
                        location = r.url.clone();
                        if location.fragment().is_none() {
                            if let Some(frag) = address.fragment() {
                                if let Ok(with_frag) = Url::parse(&format!("{location}#{frag}")) {
                                    location = with_frag;
                                }
                            }
                        }
                    }
                    // HTML §10.2.4 / §8.1.6.3: worker scripts are ALWAYS decoded as
                    // UTF-8, stripping at most one UTF-8 BOM (ignoring Content-Type charset=).
                    let bytes = r.body.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&r.body);
                    String::from_utf8_lossy(bytes).into_owned()
                }
                Ok(r) => return parent.send(FromWorker::Error(WorkerError::fetch_error(format!("The worker script at {address} could not be loaded: HTTP {}", r.status)))),
                Err(e) => return parent.send(FromWorker::Error(WorkerError::fetch_error(format!("The worker script at {address} could not be loaded: {e}")))),
            }
        }
        (None, None) => return parent.send(FromWorker::Error(WorkerError::fetch_error(format!("The worker script address {} is not a URL", script.url)))),
    };
    if terminated.load(Ordering::SeqCst) {
        return;
    }
    let document = slop_html::parse_with("<!doctype html>", &slop_html::ParseOptions { scripting: true, ..Default::default() });
    let mut host = ScriptHost::new(document, &location, &location, client.clone(), (0.0, 0.0));
    let mod_opts = slop_net::RequestOptions::default()
        .with_referrer(&location)
        .with_destination(slop_net::Destination::Script);
    host.set_module_fetcher(crate::modules::ModuleFetcher::new(client, mod_opts, Default::default()));
    host.become_worker(Parent { to: parent.to.clone(), outbox: parent.outbox.clone() }, &script.name, script.shared, script.module);
    host.set_cross_origin_isolated(isolated);
    host.set_csp(worker_csp);
    let handle = host.interrupt_handle();
    let _ = interrupt.set(handle.clone());
    if terminated.load(Ordering::SeqCst) {
        handle.store(true, Ordering::SeqCst);
        return;
    }
    // A pending `Atomics.waitAsync` makes `next_timer` look again every
    // few ms. (No waker that sends to `inbox`: the worker must not hold a
    // sender of its own inbox, or it would never see its page go away.)
    host.loaded();
    if script.module {
        if let Err(true) = host.run_worker_module_script(&text, &location.to_string()) {
            let lines = host.take_console();
            if !lines.is_empty() {
                parent.send(FromWorker::Console(lines));
            }
            parent.send(FromWorker::Error(WorkerError::fetch_error(format!(
                "Failed to load module worker script at {location}"
            ))));
            return;
        }
    } else {
        host.run_script(&text, &location.to_string(), None);
    }
    loop {
        let lines = host.take_console();
        if !lines.is_empty() {
            parent.send(FromWorker::Console(lines));
        }
        for error in host.take_worker_errors() {
            parent.send(FromWorker::Error(error));
        }
        if host.worker_closed() {
            return;
        }
        let next = host.next_timer();
        active.store(next.is_some(), Ordering::SeqCst);
        let wait = next.map_or(Duration::from_secs(3600), |due| due.saturating_duration_since(Instant::now()));
        match inbox.recv_timeout(wait) {
            Ok(ToWorker::Message(json, buffers, shared)) => {
                active.store(true, Ordering::SeqCst);
                host.worker_receive(&json, buffers, shared);
            }
            Ok(ToWorker::Terminate) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
        host.run_timers();
    }
}
