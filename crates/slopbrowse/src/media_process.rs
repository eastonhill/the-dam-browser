//! Isolated out-of-process media decoding service (`slopbrowse --media-process`,
//! Steg 3 M3.4 & M3.5 of `docs/sandbox-plan.md`).
//!
//! All native C/C++ codec libraries (`libavcodec` / FFmpeg via `dlopen`) are
//! loaded exclusively inside this dedicated process BEFORE it activates
//! [`slop_sandbox::SandboxPolicy::GpuMedia`] (Landlock + seccomp-bpf +
//! `no_new_privs` on Linux; Job Object + process mitigations on Windows).
//!
//! Neither the privileged browser process nor any sandboxed renderer process
//! ever calls `dlopen("libavcodec")` when multi-process mode is active:
//! renderers decode H.264/AAC via [`IpcCodecProvider`] over the browser broker,
//! which forwards [`slop_ipc::MediaRequest`] RPCs to [`MediaProcessHost`]. If
//! a malicious media bitstream crashes `libavcodec`, only the media process
//! dies — the browser transparently respawns it on the next request.

use slop_ipc::{
    BrokerRequest, BrokerResponse, Decode, Encode, Incoming, IpcSender, IpcVideoFrame,
    MediaRequest, MediaResponse, Transport, start_channel, tags,
};
use slop_media::codec::{
    AudioDecoder, CodecProvider, ExternalCodec, VideoDecoder, VideoFrame, VideoPixelFormat,
    VideoSample,
};
use std::collections::{HashMap, HashSet};
use std::io;

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const MEDIA_FLAG: &str = "--media-process";

/// Hard upper bound on simultaneously open video + audio decoders per renderer
/// so a compromised tab cannot exhaust media-process resources.
pub const MAX_DECODERS_PER_RENDERER: usize = 16;

fn encode_codec(codec: ExternalCodec) -> u8 {
    match codec {
        ExternalCodec::H264 => 0,
        ExternalCodec::Aac => 1,
    }
}

fn decode_codec(tag: u8) -> Option<ExternalCodec> {
    match tag {
        0 => Some(ExternalCodec::H264),
        1 => Some(ExternalCodec::Aac),
        _ => None,
    }
}

fn to_ipc_frame(f: VideoFrame) -> IpcVideoFrame {
    IpcVideoFrame {
        pts: f.pts,
        width: f.width as u32,
        height: f.height as u32,
        format: match f.format {
            VideoPixelFormat::Yuv420p => 0,
            VideoPixelFormat::Nv12 => 1,
        },
        planes: f.planes,
        strides: [f.strides[0] as u32, f.strides[1] as u32, f.strides[2] as u32],
    }
}

fn from_ipc_frame(f: IpcVideoFrame) -> VideoFrame {
    VideoFrame {
        pts: f.pts,
        width: f.width as usize,
        height: f.height as usize,
        format: match f.format {
            1 => VideoPixelFormat::Nv12,
            _ => VideoPixelFormat::Yuv420p,
        },
        planes: f.planes,
        strides: [f.strides[0] as usize, f.strides[1] as usize, f.strides[2] as usize],
    }
}

fn adopt_media_transport(args: &[String]) -> io::Result<Transport> {
    #[cfg(unix)]
    {
        let fd_str = args
            .windows(2)
            .find(|w| w[0] == crate::multiprocess::IPC_FD_FLAG)
            .map(|w| w[1].as_str())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing --ipc-fd"))?;
        let raw_fd: i32 = fd_str
            .parse()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid --ipc-fd"))?;
        // SAFETY: `raw_fd` was specifically inherited from the parent browser's `socketpair`.
        unsafe { Transport::from_inherited_fd(raw_fd) }
    }
    #[cfg(windows)]
    {
        crate::multiprocess::adopt_windows_transport(args)
    }
}

/// Entry point for `slopbrowse --media-process --ipc-fd <fd>`.
pub fn run_media_process_cli(args: &[String]) -> ! {
    let transport = match adopt_media_transport(args) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("slopbrowse-media: failed to open IPC transport: {e}");
            std::process::exit(2);
        }
    };

    // Preload `libavcodec` / FFmpeg while single-threaded and before the
    // filesystem is sealed by the OS sandbox.
    let probe = || match crate::sysdec::provider() {
        Some(p) => format!(
            "h264={} aac={}",
            p.supports(slop_media::codec::ExternalCodec::H264),
            p.supports(slop_media::codec::ExternalCodec::Aac)
        ),
        None => "none".to_string(),
    };
    // On Windows the main thread still holds the start-up impersonation
    // token here (`slop_sandbox::spawn_sandboxed`), and COM refuses to
    // activate the decoder MFTs while impersonating (E_ACCESSDENIED). A new
    // thread runs with the restricted process token, which may.
    #[cfg(windows)]
    let decoders = std::thread::spawn(probe).join().unwrap_or_else(|_| "panicked".to_string());
    #[cfg(not(windows))]
    let decoders = probe();
    eprintln!("slopbrowse-media: system decoders: {decoders}");

    // Activate OS process sandbox (`GpuMedia`: no_new_privs + Landlock +
    // seccomp-bpf + W^X on Linux; Job Object + process mitigations on Windows).
    let sandbox_summary = crate::multiprocess::lockdown_or_exit(slop_sandbox::SandboxPolicy::GpuMedia, "slopbrowse-media");
    // On Linux, `GpuMedia` Landlock + seccomp seals `/dev/dri/*` and
    // `/dev/nvidia*`, so probing `*_cuvid` / `*_qsv` / `*_v4l2m2m` always fails
    // on the first packet and replays buffered samples on CPU. Skip straight to
    // multithreaded FFmpeg software decoding once the sandbox is active.
    #[cfg(target_os = "linux")]
    if !sandbox_summary.contains("disabled") {
        crate::sysdec::disable_hwdec();
    }

    let Ok((tx, rx)) = start_channel(transport, "media-ipc") else {
        std::process::exit(2);
    };

    let mut video_decoders: HashMap<u64, Box<dyn VideoDecoder>> = HashMap::new();
    let mut audio_decoders: HashMap<u64, Box<dyn AudioDecoder>> = HashMap::new();
    let mut next_id: u64 = 1;

    while let Ok(msg) = rx.recv() {
        let Incoming::RpcRequest { req_id, tag: tags::MEDIA_RPC, payload } = msg else {
            continue;
        };
        let Ok(req) = MediaRequest::from_bytes(&payload) else {
            let _ = tx.reply(req_id, tags::MEDIA_RPC, &MediaResponse::Ok.to_bytes());
            continue;
        };
        let mut should_exit = false;
        let resp = match req {
            MediaRequest::Ping => {
                let prov = crate::sysdec::provider();
                MediaResponse::Ready {
                    pid: std::process::id(),
                    sandbox: sandbox_summary.clone(),
                    h264: prov.is_some_and(|p| p.supports(ExternalCodec::H264)),
                    aac: prov.is_some_and(|p| p.supports(ExternalCodec::Aac)),
                }
            }
            MediaRequest::Supports { codec } => {
                let supported = decode_codec(codec)
                    .is_some_and(|c| crate::sysdec::provider().is_some_and(|p| p.supports(c)));
                MediaResponse::Bool(supported)
            }
            MediaRequest::VideoOpen { codec, config } => {
                let res = decode_codec(codec)
                    .ok_or_else(|| "unknown video codec".to_string())
                    .and_then(|c| {
                        crate::sysdec::provider()
                            .ok_or_else(|| "no system video codec available".to_string())?
                            .video(c, &config)
                    })
                    .map(|dec| {
                        let id = next_id;
                        next_id += 1;
                        video_decoders.insert(id, dec);
                        id
                    });
                MediaResponse::Opened(res)
            }
            MediaRequest::VideoDecode { decoder_id, data, pts, dts, keyframe } => {
                let res = match video_decoders.get_mut(&decoder_id) {
                    Some(dec) => dec
                        .decode(VideoSample { data: &data, pts, dts, keyframe })
                        .map(|frames| frames.into_iter().map(to_ipc_frame).collect()),
                    None => Err("unknown video decoder id".into()),
                };
                MediaResponse::VideoFrames(res)
            }
            MediaRequest::VideoFinish { decoder_id } => {
                let res = match video_decoders.get_mut(&decoder_id) {
                    Some(dec) => Ok(dec.finish().into_iter().map(to_ipc_frame).collect()),
                    None => Err("unknown video decoder id".into()),
                };
                MediaResponse::VideoFrames(res)
            }
            MediaRequest::VideoClose { decoder_id } => {
                video_decoders.remove(&decoder_id);
                MediaResponse::Ok
            }
            MediaRequest::AudioOpen { codec, config } => {
                let res = decode_codec(codec)
                    .ok_or_else(|| "unknown audio codec".to_string())
                    .and_then(|c| {
                        crate::sysdec::provider()
                            .ok_or_else(|| "no system audio codec available".to_string())?
                            .audio(c, &config)
                    })
                    .map(|dec| {
                        let sr = dec.sample_rate();
                        let ch = dec.channels();
                        let id = next_id;
                        next_id += 1;
                        audio_decoders.insert(id, dec);
                        (id, sr, ch)
                    });
                MediaResponse::AudioOpened(res)
            }
            MediaRequest::AudioDecode { decoder_id, data } => {
                let res = match audio_decoders.get_mut(&decoder_id) {
                    Some(dec) => dec.decode(&data),
                    None => Err("unknown audio decoder id".into()),
                };
                MediaResponse::AudioSamples(res)
            }
            MediaRequest::AudioClose { decoder_id } => {
                audio_decoders.remove(&decoder_id);
                MediaResponse::Ok
            }
            MediaRequest::RunSandboxSelfTest => {
                let (ok, detail) = crate::multiprocess::sandbox_selftest();
                MediaResponse::SelfTest { ok, detail }
            }
            MediaRequest::Shutdown => {
                should_exit = true;
                MediaResponse::Ok
            }
        };
        let _ = tx.reply(req_id, tags::MEDIA_RPC, &resp.to_bytes());
        if should_exit {
            break;
        }
    }
    tx.shutdown();
    std::process::exit(0);
}

// ---------------------------------------------------------------------------
// Browser-side handle (`MediaProcessHost`)
// ---------------------------------------------------------------------------

/// Browser-owned handle to the sandboxed `--media-process` child.
pub struct MediaProcessHost {
    tx: IpcSender,
    child: Mutex<crate::multiprocess::ChildProc>,
    #[allow(dead_code)]
    pid: u32,
}

impl MediaProcessHost {
    /// Spawn a fresh sandboxed media utility process (`slopbrowse --media-process`).
    pub fn spawn() -> Result<Self, String> {
        let (child, transport, stderr) = crate::multiprocess::spawn_child_process(MEDIA_FLAG)?;
        let pid = child.id();
        if let Some(stderr) = stderr {
            crate::diag::capture_child_stderr("media", pid, stderr);
        }
        crate::diag::event("media_process_started", &[("pid", pid.to_string())]);
        let (tx, rx) = start_channel(transport, "browser-media-ipc")
            .map_err(|e| format!("start media IPC channel failed: {e}"))?;
        // Drain unexpected incoming pushes so the reader thread stays healthy.
        std::thread::Builder::new()
            .name(format!("media-drain-{pid}"))
            .spawn(move || {
                while rx.recv().is_ok() {}
                // The channel closed: the process ended (or is ending).
                let last = crate::diag::last_lines(pid, Duration::from_secs(1));
                crate::diag::event("media_process_ended", &[("pid", pid.to_string()), ("last_lines", last.join("\n"))]);
            })
            .map_err(|e| format!("spawn media drain failed: {e}"))?;

        Ok(Self { tx, child: Mutex::new(child), pid })
    }

    #[allow(dead_code)]
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn is_alive(&self) -> bool {
        !self.tx.is_closed()
    }

    /// Forward raw serialized [`MediaRequest`] bytes to the media process and
    /// return raw serialized [`MediaResponse`] bytes.
    pub fn call_raw(&self, raw_request: &[u8]) -> Result<Vec<u8>, String> {
        self.tx.call(tags::MEDIA_RPC, raw_request).map_err(|e| e.to_string())
    }

    #[allow(dead_code)]
    pub fn request(&self, req: &MediaRequest) -> Result<MediaResponse, String> {
        let raw = self.call_raw(&req.to_bytes())?;
        MediaResponse::from_bytes(&raw).map_err(|e| e.to_string())
    }

    #[allow(dead_code)]
    pub fn ping(&self) -> Result<(u32, String), String> {
        match self.request(&MediaRequest::Ping)? {
            MediaResponse::Ready { pid, sandbox, .. } => Ok((pid, sandbox)),
            other => Err(format!("unexpected ping reply: {other:?}")),
        }
    }

    #[allow(dead_code)]
    pub fn run_sandbox_selftest(&self) -> Result<(bool, String), String> {
        match self.request(&MediaRequest::RunSandboxSelfTest)? {
            MediaResponse::SelfTest { ok, detail } => Ok((ok, detail)),
            other => Err(format!("unexpected selftest reply: {other:?}")),
        }
    }
}

impl Drop for MediaProcessHost {
    fn drop(&mut self) {
        let _ = self.tx.call(tags::MEDIA_RPC, &MediaRequest::Shutdown.to_bytes());
        self.tx.shutdown();
        if let Ok(mut c) = self.child.lock() {
            let deadline = Instant::now() + Duration::from_millis(200);
            loop {
                match c.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                    _ => {
                        let _ = c.kill();
                        let _ = c.wait();
                        break;
                    }
                }
            }
        }
    }
}

#[derive(Default)]
struct RendererMediaOwnership {
    video_ids: HashSet<u64>,
    audio_ids: HashSet<u64>,
    pending_opens: usize,
}

impl RendererMediaOwnership {
    fn total_count(&self) -> usize {
        self.video_ids.len() + self.audio_ids.len() + self.pending_opens
    }

    fn is_empty(&self) -> bool {
        self.video_ids.is_empty() && self.audio_ids.is_empty() && self.pending_opens == 0
    }
}

#[derive(Default)]
struct MediaOwnershipRegistry {
    /// Incremented whenever the underlying media process dies or respawns so
    /// decoder IDs from an old media process cannot alias IDs in a new one.
    generation: u64,
    by_renderer: HashMap<u64, RendererMediaOwnership>,
}

impl MediaOwnershipRegistry {
    fn reset_on_respawn(&mut self) -> u64 {
        self.by_renderer.clear();
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    fn can_open(&self, renderer_id: u64) -> bool {
        self.by_renderer.get(&renderer_id).map_or(0, RendererMediaOwnership::total_count) < MAX_DECODERS_PER_RENDERER
    }

    fn reserve_open(&mut self, renderer_id: u64, expected_gen: u64) -> Result<(), String> {
        if self.generation != expected_gen {
            return Err("media process restarted during decoder open".into());
        }
        let entry = self.by_renderer.entry(renderer_id).or_default();
        if entry.total_count() >= MAX_DECODERS_PER_RENDERER {
            return Err("too many open decoders for renderer".into());
        }
        entry.pending_opens += 1;
        Ok(())
    }

    fn finish_video_open(&mut self, renderer_id: u64, expected_gen: u64, decoder_id: Option<u64>) {
        if self.generation != expected_gen {
            return;
        }
        if let Some(entry) = self.by_renderer.get_mut(&renderer_id) {
            entry.pending_opens = entry.pending_opens.saturating_sub(1);
            if let Some(id) = decoder_id {
                entry.video_ids.insert(id);
            }
            if entry.is_empty() {
                self.by_renderer.remove(&renderer_id);
            }
        }
    }

    fn finish_audio_open(&mut self, renderer_id: u64, expected_gen: u64, decoder_id: Option<u64>) {
        if self.generation != expected_gen {
            return;
        }
        if let Some(entry) = self.by_renderer.get_mut(&renderer_id) {
            entry.pending_opens = entry.pending_opens.saturating_sub(1);
            if let Some(id) = decoder_id {
                entry.audio_ids.insert(id);
            }
            if entry.is_empty() {
                self.by_renderer.remove(&renderer_id);
            }
        }
    }

    fn owns_video(&self, renderer_id: u64, decoder_id: u64) -> bool {
        self.by_renderer.get(&renderer_id).is_some_and(|e| e.video_ids.contains(&decoder_id))
    }

    fn owns_audio(&self, renderer_id: u64, decoder_id: u64) -> bool {
        self.by_renderer.get(&renderer_id).is_some_and(|e| e.audio_ids.contains(&decoder_id))
    }

    fn take_video(&mut self, renderer_id: u64, decoder_id: u64) -> bool {
        let Some(entry) = self.by_renderer.get_mut(&renderer_id) else {
            return false;
        };
        let removed = entry.video_ids.remove(&decoder_id);
        if entry.is_empty() {
            self.by_renderer.remove(&renderer_id);
        }
        removed
    }

    fn take_audio(&mut self, renderer_id: u64, decoder_id: u64) -> bool {
        let Some(entry) = self.by_renderer.get_mut(&renderer_id) else {
            return false;
        };
        let removed = entry.audio_ids.remove(&decoder_id);
        if entry.is_empty() {
            self.by_renderer.remove(&renderer_id);
        }
        removed
    }

    fn take_all(&mut self, renderer_id: u64) -> (Vec<u64>, Vec<u64>) {
        let Some(entry) = self.by_renderer.remove(&renderer_id) else {
            return (Vec::new(), Vec::new());
        };
        (entry.video_ids.into_iter().collect(), entry.audio_ids.into_iter().collect())
    }
}

fn media_error_for_request(req: &MediaRequest, msg: String) -> Vec<u8> {
    match req {
        MediaRequest::Supports { .. } => MediaResponse::Bool(false).to_bytes(),
        MediaRequest::VideoOpen { .. } => MediaResponse::Opened(Err(msg)).to_bytes(),
        MediaRequest::VideoDecode { .. } | MediaRequest::VideoFinish { .. } => MediaResponse::VideoFrames(Err(msg)).to_bytes(),
        MediaRequest::AudioOpen { .. } => MediaResponse::AudioOpened(Err(msg)).to_bytes(),
        MediaRequest::AudioDecode { .. } => MediaResponse::AudioSamples(Err(msg)).to_bytes(),
        MediaRequest::VideoClose { .. } | MediaRequest::AudioClose { .. } => MediaResponse::Opened(Err(msg)).to_bytes(),
        MediaRequest::Ping | MediaRequest::RunSandboxSelfTest | MediaRequest::Shutdown => MediaResponse::Opened(Err(msg)).to_bytes(),
    }
}

/// Abstract backend for [`MediaBrokerProxy`], backed by the shared
/// [`MediaProcessHost`] in production and an in-memory mock in unit tests.
trait MediaBackend {
    /// Ensure a live media process exists, returning its generation ID. If a
    /// respawn occurred, `on_respawn` is invoked to clear stale ownership maps.
    fn acquire(&self, on_respawn: &mut dyn FnMut() -> u64) -> Result<u64, String>;

    /// Send raw request bytes to the media process for `generation`.
    fn call_raw(&self, generation: u64, raw_request: &[u8]) -> Result<Vec<u8>, String>;

    /// Mark `generation` as dead (after a crash/disconnect) so the next call respawns.
    fn mark_dead(&self, generation: u64);

    /// Send a best-effort close RPC ONLY if a live media process already exists
    /// (never spawns a fresh process just to close stale decoders).
    fn send_if_alive(&self, raw_request: &[u8]);
}

struct SharedMediaBackend {
    host: Mutex<Option<(u64, Arc<MediaProcessHost>)>>,
}

impl SharedMediaBackend {
    fn new() -> Self {
        Self { host: Mutex::new(None) }
    }
}

impl MediaBackend for SharedMediaBackend {
    fn acquire(&self, on_respawn: &mut dyn FnMut() -> u64) -> Result<u64, String> {
        let mut guard = self.host.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((generation, host)) = guard.as_ref()
            && host.is_alive()
        {
            return Ok(*generation);
        }
        let fresh = Arc::new(MediaProcessHost::spawn()?);
        let new_gen = on_respawn();
        *guard = Some((new_gen, fresh));
        Ok(new_gen)
    }

    fn call_raw(&self, generation: u64, raw_request: &[u8]) -> Result<Vec<u8>, String> {
        let host = {
            let guard = self.host.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_ref() {
                Some((cur_gen, h)) if *cur_gen == generation && h.is_alive() => Arc::clone(h),
                _ => return Err("media process restarted or disconnected".into()),
            }
        };
        host.call_raw(raw_request)
    }

    fn mark_dead(&self, generation: u64) {
        let mut guard = self.host.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(|(cur_gen, _)| *cur_gen == generation) {
            *guard = None;
        }
    }

    fn send_if_alive(&self, raw_request: &[u8]) {
        let host = {
            let guard = self.host.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().filter(|(_, h)| h.is_alive()).map(|(_, h)| Arc::clone(h))
        };
        if let Some(h) = host {
            let _ = h.call_raw(raw_request);
        }
    }
}

struct MediaBrokerProxy<B: MediaBackend> {
    registry: Mutex<MediaOwnershipRegistry>,
    backend: B,
}

impl<B: MediaBackend> MediaBrokerProxy<B> {
    fn new(backend: B) -> Self {
        Self { registry: Mutex::new(MediaOwnershipRegistry::default()), backend }
    }

    fn forward_for_renderer(&self, renderer_id: u64, raw_request: &[u8]) -> Vec<u8> {
        let Ok(req) = MediaRequest::from_bytes(raw_request) else {
            return MediaResponse::Opened(Err("malformed media request".into())).to_bytes();
        };

        // 1. Refuse privileged control requests from untrusted renderers before
        //    ever touching or spawning the shared media process.
        match &req {
            MediaRequest::Shutdown | MediaRequest::Ping | MediaRequest::RunSandboxSelfTest => {
                return MediaResponse::Opened(Err("disallowed media request from renderer".into())).to_bytes();
            }
            MediaRequest::VideoOpen { .. } | MediaRequest::AudioOpen { .. } => {
                let reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
                if !reg.can_open(renderer_id) {
                    return media_error_for_request(&req, "too many open decoders for renderer".into());
                }
            }
            MediaRequest::VideoDecode { decoder_id, .. } | MediaRequest::VideoFinish { decoder_id } => {
                let reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
                if !reg.owns_video(renderer_id, *decoder_id) {
                    return media_error_for_request(&req, "decoder id not owned by renderer".into());
                }
            }
            MediaRequest::VideoClose { decoder_id } => {
                let mut reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
                if !reg.take_video(renderer_id, *decoder_id) {
                    return media_error_for_request(&req, "decoder id not owned by renderer".into());
                }
            }
            MediaRequest::AudioDecode { decoder_id, .. } => {
                let reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
                if !reg.owns_audio(renderer_id, *decoder_id) {
                    return media_error_for_request(&req, "decoder id not owned by renderer".into());
                }
            }
            MediaRequest::AudioClose { decoder_id } => {
                let mut reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
                if !reg.take_audio(renderer_id, *decoder_id) {
                    return media_error_for_request(&req, "decoder id not owned by renderer".into());
                }
            }
            MediaRequest::Supports { .. } => {}
        }

        // 2. Ensure a live media process exists (clearing ownership maps if it respawned).
        let generation = match self.backend.acquire(&mut || {
            let mut reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.reset_on_respawn()
        }) {
            Ok(generation) => generation,
            Err(e) => return media_error_for_request(&req, e),
        };

        // 3. Reserve decoder quota slot under the live generation for Open requests.
        let is_video_open = matches!(req, MediaRequest::VideoOpen { .. });
        let is_audio_open = matches!(req, MediaRequest::AudioOpen { .. });
        if is_video_open || is_audio_open {
            let mut reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(e) = reg.reserve_open(renderer_id, generation) {
                return media_error_for_request(&req, e);
            }
        }

        // 4. Forward RPC without holding the registry lock.
        match self.backend.call_raw(generation, raw_request) {
            Ok(reply) => {
                if is_video_open {
                    let opened_id = match MediaResponse::from_bytes(&reply) {
                        Ok(MediaResponse::Opened(Ok(id))) => Some(id),
                        _ => None,
                    };
                    let mut reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
                    reg.finish_video_open(renderer_id, generation, opened_id);
                } else if is_audio_open {
                    let opened_id = match MediaResponse::from_bytes(&reply) {
                        Ok(MediaResponse::AudioOpened(Ok((id, _, _)))) => Some(id),
                        _ => None,
                    };
                    let mut reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
                    reg.finish_audio_open(renderer_id, generation, opened_id);
                }
                reply
            }
            Err(e) => {
                self.backend.mark_dead(generation);
                {
                    let mut reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
                    if reg.generation == generation {
                        reg.reset_on_respawn();
                    }
                }
                media_error_for_request(&req, format!("media process crashed or disconnected: {e}"))
            }
        }
    }

    fn cleanup_renderer(&self, renderer_id: u64) {
        let (video_ids, audio_ids) = {
            let mut reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.take_all(renderer_id)
        };
        for decoder_id in video_ids {
            self.backend.send_if_alive(&MediaRequest::VideoClose { decoder_id }.to_bytes());
        }
        for decoder_id in audio_ids {
            self.backend.send_if_alive(&MediaRequest::AudioClose { decoder_id }.to_bytes());
        }
    }
}

fn shared_media_proxy() -> &'static MediaBrokerProxy<SharedMediaBackend> {
    static PROXY: OnceLock<MediaBrokerProxy<SharedMediaBackend>> = OnceLock::new();
    PROXY.get_or_init(|| MediaBrokerProxy::new(SharedMediaBackend::new()))
}

/// Forward a serialized [`MediaRequest`] on behalf of `renderer_id` to the
/// lazily spawned (and automatically crash-recovered) shared [`MediaProcessHost`].
///
/// Enforces per-renderer security invariants:
/// - Rejects malformed requests and privileged control messages (`Shutdown`,
///   `Ping`, `RunSandboxSelfTest`) from untrusted renderers.
/// - Enforces [`MAX_DECODERS_PER_RENDERER`] open decoders per renderer.
/// - Tracks owned `video_ids` / `audio_ids` per `renderer_id` and blocks
///   cross-renderer `VideoDecode`/`VideoFinish`/`VideoClose`/`AudioDecode`/`AudioClose`.
/// - Clears all ownership state whenever the shared media process crashes/respawns.
pub fn forward_media_rpc_for_renderer(renderer_id: u64, raw_request: &[u8]) -> Vec<u8> {
    shared_media_proxy().forward_for_renderer(renderer_id, raw_request)
}

/// Close and release all media decoders still owned by `renderer_id` (call
/// when a renderer exits, crashes, or is torn down).
#[allow(dead_code)]
pub fn cleanup_renderer_media(renderer_id: u64) {
    shared_media_proxy().cleanup_renderer(renderer_id);
}

/// Legacy wrapper forwarding a renderer media RPC under renderer ID `0`.
/// Prefer [`forward_media_rpc_for_renderer`] paired with [`cleanup_renderer_media`].
#[allow(dead_code)]
pub fn forward_media_rpc(raw_request: &[u8]) -> Vec<u8> {
    forward_media_rpc_for_renderer(0, raw_request)
}

// ---------------------------------------------------------------------------
// Renderer-side `CodecProvider` over IPC (`IpcCodecProvider`)
// ---------------------------------------------------------------------------

/// Installed inside every sandboxed renderer via [`crate::sysdec::set_broker`]
/// so H.264/AAC decoding happens exclusively inside `--media-process`.
pub struct IpcCodecProvider {
    tx: IpcSender,
}

impl IpcCodecProvider {
    pub fn new(tx: IpcSender) -> Self {
        Self { tx }
    }

    fn rpc(&self, req: &MediaRequest) -> Result<MediaResponse, String> {
        let broker_req = BrokerRequest::MediaRpc(req.to_bytes());
        let raw = self.tx.call(tags::BROKER_RPC, &broker_req.to_bytes()).map_err(|e| e.to_string())?;
        let resp = BrokerResponse::from_bytes(&raw).map_err(|e| e.to_string())?;
        match resp {
            BrokerResponse::MediaReply(bytes) => MediaResponse::from_bytes(&bytes).map_err(|e| e.to_string()),
            other => Err(format!("unexpected broker media reply: {other:?}")),
        }
    }
}

impl CodecProvider for IpcCodecProvider {
    fn supports(&self, codec: ExternalCodec) -> bool {
        matches!(self.rpc(&MediaRequest::Supports { codec: encode_codec(codec) }), Ok(MediaResponse::Bool(true)))
    }

    fn video(&self, codec: ExternalCodec, config: &[u8]) -> Result<Box<dyn VideoDecoder>, String> {
        match self.rpc(&MediaRequest::VideoOpen { codec: encode_codec(codec), config: config.to_vec() })? {
            MediaResponse::Opened(Ok(decoder_id)) => Ok(Box::new(IpcVideoDecoder { tx: self.tx.clone(), decoder_id })),
            MediaResponse::Opened(Err(e)) => Err(e),
            other => Err(format!("unexpected video open reply: {other:?}")),
        }
    }

    fn audio(&self, codec: ExternalCodec, config: &[u8]) -> Result<Box<dyn AudioDecoder>, String> {
        match self.rpc(&MediaRequest::AudioOpen { codec: encode_codec(codec), config: config.to_vec() })? {
            MediaResponse::AudioOpened(Ok((decoder_id, sample_rate, channels))) => {
                Ok(Box::new(IpcAudioDecoder { tx: self.tx.clone(), decoder_id, sample_rate, channels }))
            }
            MediaResponse::AudioOpened(Err(e)) => Err(e),
            other => Err(format!("unexpected audio open reply: {other:?}")),
        }
    }
}

struct IpcVideoDecoder {
    tx: IpcSender,
    decoder_id: u64,
}

impl VideoDecoder for IpcVideoDecoder {
    fn decode(&mut self, sample: VideoSample<'_>) -> Result<Vec<VideoFrame>, String> {
        let provider = IpcCodecProvider { tx: self.tx.clone() };
        let req = MediaRequest::VideoDecode {
            decoder_id: self.decoder_id,
            data: sample.data.to_vec(),
            pts: sample.pts,
            dts: sample.dts,
            keyframe: sample.keyframe,
        };
        match provider.rpc(&req)? {
            MediaResponse::VideoFrames(Ok(frames)) => Ok(frames.into_iter().map(from_ipc_frame).collect()),
            MediaResponse::VideoFrames(Err(e)) => Err(e),
            other => Err(format!("unexpected video decode reply: {other:?}")),
        }
    }

    fn finish(&mut self) -> Vec<VideoFrame> {
        let provider = IpcCodecProvider { tx: self.tx.clone() };
        match provider.rpc(&MediaRequest::VideoFinish { decoder_id: self.decoder_id }) {
            Ok(MediaResponse::VideoFrames(Ok(frames))) => frames.into_iter().map(from_ipc_frame).collect(),
            _ => Vec::new(),
        }
    }
}

impl Drop for IpcVideoDecoder {
    fn drop(&mut self) {
        if !self.tx.is_closed() {
            let provider = IpcCodecProvider { tx: self.tx.clone() };
            let _ = provider.rpc(&MediaRequest::VideoClose { decoder_id: self.decoder_id });
        }
    }
}

struct IpcAudioDecoder {
    tx: IpcSender,
    decoder_id: u64,
    sample_rate: u32,
    channels: u16,
}

impl AudioDecoder for IpcAudioDecoder {
    fn decode(&mut self, data: &[u8]) -> Result<Vec<f32>, String> {
        let provider = IpcCodecProvider { tx: self.tx.clone() };
        let req = MediaRequest::AudioDecode { decoder_id: self.decoder_id, data: data.to_vec() };
        match provider.rpc(&req)? {
            MediaResponse::AudioSamples(Ok(pcm)) => Ok(pcm),
            MediaResponse::AudioSamples(Err(e)) => Err(e),
            other => Err(format!("unexpected audio decode reply: {other:?}")),
        }
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }
}

impl Drop for IpcAudioDecoder {
    fn drop(&mut self) {
        if !self.tx.is_closed() {
            let provider = IpcCodecProvider { tx: self.tx.clone() };
            let _ = provider.rpc(&MediaRequest::AudioClose { decoder_id: self.decoder_id });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockMediaState {
        alive: bool,
        generation: u64,
        next_id: u64,
        video_ids: HashSet<u64>,
        audio_ids: HashSet<u64>,
        shutdown_seen: bool,
        ping_seen: bool,
        selftest_seen: bool,
        closed_video: Vec<u64>,
        closed_audio: Vec<u64>,
        fail_next_call: bool,
    }

    impl Default for MockMediaState {
        fn default() -> Self {
            Self {
                alive: false,
                generation: 0,
                next_id: 1,
                video_ids: HashSet::new(),
                audio_ids: HashSet::new(),
                shutdown_seen: false,
                ping_seen: false,
                selftest_seen: false,
                closed_video: Vec::new(),
                closed_audio: Vec::new(),
                fail_next_call: false,
            }
        }
    }

    struct MockMediaBackend {
        state: Mutex<MockMediaState>,
    }

    impl MockMediaBackend {
        fn new() -> Self {
            Self { state: Mutex::new(MockMediaState::default()) }
        }

        fn simulate_crash(&self) {
            let mut s = self.state.lock().unwrap();
            s.alive = false;
            s.next_id = 1;
            s.video_ids.clear();
            s.audio_ids.clear();
        }
    }

    impl MediaBackend for MockMediaBackend {
        fn acquire(&self, on_respawn: &mut dyn FnMut() -> u64) -> Result<u64, String> {
            let mut s = self.state.lock().unwrap();
            if s.alive {
                return Ok(s.generation);
            }
            s.alive = true;
            s.next_id = 1;
            s.video_ids.clear();
            s.audio_ids.clear();
            s.generation = on_respawn();
            Ok(s.generation)
        }

        fn call_raw(&self, generation: u64, raw_request: &[u8]) -> Result<Vec<u8>, String> {
            let mut s = self.state.lock().unwrap();
            if !s.alive || s.generation != generation {
                return Err("mock media process dead".into());
            }
            if s.fail_next_call {
                s.fail_next_call = false;
                s.alive = false;
                s.video_ids.clear();
                s.audio_ids.clear();
                return Err("simulated crash".into());
            }
            let req = MediaRequest::from_bytes(raw_request).map_err(|e| e.to_string())?;
            let resp = match req {
                MediaRequest::Ping => {
                    s.ping_seen = true;
                    MediaResponse::Ready { pid: 1, sandbox: "mock".into(), h264: true, aac: true }
                }
                MediaRequest::RunSandboxSelfTest => {
                    s.selftest_seen = true;
                    MediaResponse::SelfTest { ok: true, detail: "mock".into() }
                }
                MediaRequest::Shutdown => {
                    s.shutdown_seen = true;
                    s.alive = false;
                    MediaResponse::Ok
                }
                MediaRequest::Supports { .. } => MediaResponse::Bool(true),
                MediaRequest::VideoOpen { .. } => {
                    let id = s.next_id;
                    s.next_id += 1;
                    s.video_ids.insert(id);
                    MediaResponse::Opened(Ok(id))
                }
                MediaRequest::VideoDecode { decoder_id, .. } | MediaRequest::VideoFinish { decoder_id } => {
                    if s.video_ids.contains(&decoder_id) {
                        MediaResponse::VideoFrames(Ok(Vec::new()))
                    } else {
                        MediaResponse::VideoFrames(Err("unknown video decoder id".into()))
                    }
                }
                MediaRequest::VideoClose { decoder_id } => {
                    s.video_ids.remove(&decoder_id);
                    s.closed_video.push(decoder_id);
                    MediaResponse::Ok
                }
                MediaRequest::AudioOpen { .. } => {
                    let id = s.next_id;
                    s.next_id += 1;
                    s.audio_ids.insert(id);
                    MediaResponse::AudioOpened(Ok((id, 48000, 2)))
                }
                MediaRequest::AudioDecode { decoder_id, .. } => {
                    if s.audio_ids.contains(&decoder_id) {
                        MediaResponse::AudioSamples(Ok(vec![0.0; 4]))
                    } else {
                        MediaResponse::AudioSamples(Err("unknown audio decoder id".into()))
                    }
                }
                MediaRequest::AudioClose { decoder_id } => {
                    s.audio_ids.remove(&decoder_id);
                    s.closed_audio.push(decoder_id);
                    MediaResponse::Ok
                }
            };
            Ok(resp.to_bytes())
        }

        fn mark_dead(&self, generation: u64) {
            let mut s = self.state.lock().unwrap();
            if s.generation == generation {
                s.alive = false;
            }
        }

        fn send_if_alive(&self, raw_request: &[u8]) {
            let generation = {
                let s = self.state.lock().unwrap();
                if !s.alive {
                    return;
                }
                s.generation
            };
            let _ = self.call_raw(generation, raw_request);
        }
    }

    #[test]
    fn privileged_control_requests_and_malformed_payloads_are_blocked_from_renderers() {
        let proxy = MediaBrokerProxy::new(MockMediaBackend::new());

        for req in [MediaRequest::Shutdown, MediaRequest::Ping, MediaRequest::RunSandboxSelfTest] {
            let reply = proxy.forward_for_renderer(100, &req.to_bytes());
            match MediaResponse::from_bytes(&reply).expect("decode reply") {
                MediaResponse::Opened(Err(msg)) => assert!(msg.contains("disallowed"), "unexpected error: {msg}"),
                other => panic!("expected disallowed error for {req:?}, got {other:?}"),
            }
        }

        // Malformed bytes are rejected without ever starting/contacting the backend.
        let bad_reply = proxy.forward_for_renderer(100, &[0xfe, 0xff, 0x01]);
        assert!(matches!(MediaResponse::from_bytes(&bad_reply), Ok(MediaResponse::Opened(Err(_)))));

        let st = proxy.backend.state.lock().unwrap();
        assert!(!st.alive, "blocked requests must never spawn the media process");
        assert!(!st.shutdown_seen && !st.ping_seen && !st.selftest_seen);

        // Also verify the public entry point blocks Shutdown without spawning anything.
        let pub_reply = forward_media_rpc_for_renderer(999, &MediaRequest::Shutdown.to_bytes());
        assert!(matches!(MediaResponse::from_bytes(&pub_reply), Ok(MediaResponse::Opened(Err(_)))));
    }

    #[test]
    fn cross_renderer_decoder_access_is_denied() {
        let proxy = MediaBrokerProxy::new(MockMediaBackend::new());
        let renderer_a = 1001;
        let renderer_b = 2002;

        // Renderer A opens one video decoder and one audio decoder.
        let v_reply = proxy.forward_for_renderer(renderer_a, &MediaRequest::VideoOpen { codec: 0, config: vec![] }.to_bytes());
        let video_id = match MediaResponse::from_bytes(&v_reply).unwrap() {
            MediaResponse::Opened(Ok(id)) => id,
            other => panic!("expected Opened(Ok), got {other:?}"),
        };
        let a_reply = proxy.forward_for_renderer(renderer_a, &MediaRequest::AudioOpen { codec: 1, config: vec![] }.to_bytes());
        let audio_id = match MediaResponse::from_bytes(&a_reply).unwrap() {
            MediaResponse::AudioOpened(Ok((id, _, _))) => id,
            other => panic!("expected AudioOpened(Ok), got {other:?}"),
        };

        // Compromised Renderer B attempts VideoDecode, VideoFinish, VideoClose on Renderer A's video_id.
        let b_vdec = proxy.forward_for_renderer(
            renderer_b,
            &MediaRequest::VideoDecode { decoder_id: video_id, data: vec![1, 2], pts: 0.0, dts: 0.0, keyframe: true }.to_bytes(),
        );
        assert!(matches!(MediaResponse::from_bytes(&b_vdec), Ok(MediaResponse::VideoFrames(Err(_)))));

        let b_vfin = proxy.forward_for_renderer(renderer_b, &MediaRequest::VideoFinish { decoder_id: video_id }.to_bytes());
        assert!(matches!(MediaResponse::from_bytes(&b_vfin), Ok(MediaResponse::VideoFrames(Err(_)))));

        let b_vclose = proxy.forward_for_renderer(renderer_b, &MediaRequest::VideoClose { decoder_id: video_id }.to_bytes());
        assert!(matches!(MediaResponse::from_bytes(&b_vclose), Ok(MediaResponse::Opened(Err(_)))));

        // Compromised Renderer B attempts AudioDecode and AudioClose on Renderer A's audio_id.
        let b_adec = proxy.forward_for_renderer(renderer_b, &MediaRequest::AudioDecode { decoder_id: audio_id, data: vec![3, 4] }.to_bytes());
        assert!(matches!(MediaResponse::from_bytes(&b_adec), Ok(MediaResponse::AudioSamples(Err(_)))));

        let b_aclose = proxy.forward_for_renderer(renderer_b, &MediaRequest::AudioClose { decoder_id: audio_id }.to_bytes());
        assert!(matches!(MediaResponse::from_bytes(&b_aclose), Ok(MediaResponse::Opened(Err(_)))));

        // Renderer A's decoders must STILL be alive and usable by Renderer A!
        let a_vdec = proxy.forward_for_renderer(
            renderer_a,
            &MediaRequest::VideoDecode { decoder_id: video_id, data: vec![1, 2], pts: 0.0, dts: 0.0, keyframe: true }.to_bytes(),
        );
        assert!(matches!(MediaResponse::from_bytes(&a_vdec), Ok(MediaResponse::VideoFrames(Ok(_)))));

        let a_adec = proxy.forward_for_renderer(renderer_a, &MediaRequest::AudioDecode { decoder_id: audio_id, data: vec![3, 4] }.to_bytes());
        assert!(matches!(MediaResponse::from_bytes(&a_adec), Ok(MediaResponse::AudioSamples(Ok(_)))));

        // Once Renderer A closes its own video decoder, even Renderer A can no longer use it.
        let a_vclose = proxy.forward_for_renderer(renderer_a, &MediaRequest::VideoClose { decoder_id: video_id }.to_bytes());
        assert!(matches!(MediaResponse::from_bytes(&a_vclose), Ok(MediaResponse::Ok)));
        let a_vdec_after = proxy.forward_for_renderer(
            renderer_a,
            &MediaRequest::VideoDecode { decoder_id: video_id, data: vec![], pts: 0.0, dts: 0.0, keyframe: false }.to_bytes(),
        );
        assert!(matches!(MediaResponse::from_bytes(&a_vdec_after), Ok(MediaResponse::VideoFrames(Err(_)))));
    }

    #[test]
    fn cleanup_renderer_media_closes_only_that_renderers_decoders() {
        let proxy = MediaBrokerProxy::new(MockMediaBackend::new());
        let renderer_a = 10;
        let renderer_b = 20;

        let va = match MediaResponse::from_bytes(
            &proxy.forward_for_renderer(renderer_a, &MediaRequest::VideoOpen { codec: 0, config: vec![] }.to_bytes()),
        )
        .unwrap()
        {
            MediaResponse::Opened(Ok(id)) => id,
            other => panic!("{other:?}"),
        };
        let aa = match MediaResponse::from_bytes(
            &proxy.forward_for_renderer(renderer_a, &MediaRequest::AudioOpen { codec: 1, config: vec![] }.to_bytes()),
        )
        .unwrap()
        {
            MediaResponse::AudioOpened(Ok((id, _, _))) => id,
            other => panic!("{other:?}"),
        };
        let vb = match MediaResponse::from_bytes(
            &proxy.forward_for_renderer(renderer_b, &MediaRequest::VideoOpen { codec: 0, config: vec![] }.to_bytes()),
        )
        .unwrap()
        {
            MediaResponse::Opened(Ok(id)) => id,
            other => panic!("{other:?}"),
        };

        proxy.cleanup_renderer(renderer_a);

        // Renderer A's decoders were closed in the backend and removed from ownership.
        {
            let st = proxy.backend.state.lock().unwrap();
            assert!(st.closed_video.contains(&va));
            assert!(st.closed_audio.contains(&aa));
            assert!(!st.video_ids.contains(&va));
            assert!(!st.audio_ids.contains(&aa));
            assert!(st.video_ids.contains(&vb), "Renderer B's decoder must remain open");
        }

        let a_retry = proxy.forward_for_renderer(renderer_a, &MediaRequest::VideoFinish { decoder_id: va }.to_bytes());
        assert!(matches!(MediaResponse::from_bytes(&a_retry), Ok(MediaResponse::VideoFrames(Err(_)))));

        let b_still_ok = proxy.forward_for_renderer(renderer_b, &MediaRequest::VideoFinish { decoder_id: vb }.to_bytes());
        assert!(matches!(MediaResponse::from_bytes(&b_still_ok), Ok(MediaResponse::VideoFrames(Ok(_)))));
    }

    #[test]
    fn per_renderer_decoder_cap_and_respawn_reset_are_enforced() {
        let proxy = MediaBrokerProxy::new(MockMediaBackend::new());
        let renderer_a = 1;
        let renderer_b = 2;

        // Open MAX_DECODERS_PER_RENDERER decoders for Renderer A.
        let mut a_ids = Vec::new();
        for i in 0..MAX_DECODERS_PER_RENDERER {
            let reply = if i % 2 == 0 {
                proxy.forward_for_renderer(renderer_a, &MediaRequest::VideoOpen { codec: 0, config: vec![] }.to_bytes())
            } else {
                proxy.forward_for_renderer(renderer_a, &MediaRequest::AudioOpen { codec: 1, config: vec![] }.to_bytes())
            };
            match MediaResponse::from_bytes(&reply).unwrap() {
                MediaResponse::Opened(Ok(id)) => a_ids.push((true, id)),
                MediaResponse::AudioOpened(Ok((id, _, _))) => a_ids.push((false, id)),
                other => panic!("open #{i} failed: {other:?}"),
            }
        }

        // The 17th open for Renderer A must be refused.
        let over_v = proxy.forward_for_renderer(renderer_a, &MediaRequest::VideoOpen { codec: 0, config: vec![] }.to_bytes());
        assert!(matches!(MediaResponse::from_bytes(&over_v), Ok(MediaResponse::Opened(Err(_)))));
        let over_a = proxy.forward_for_renderer(renderer_a, &MediaRequest::AudioOpen { codec: 1, config: vec![] }.to_bytes());
        assert!(matches!(MediaResponse::from_bytes(&over_a), Ok(MediaResponse::AudioOpened(Err(_)))));

        // Renderer B still has its own independent quota.
        let b_open = proxy.forward_for_renderer(renderer_b, &MediaRequest::VideoOpen { codec: 0, config: vec![] }.to_bytes());
        assert!(matches!(MediaResponse::from_bytes(&b_open), Ok(MediaResponse::Opened(Ok(_)))));

        // Simulate a media process crash and respawn: Renderer B opens decoder ID 1 in the fresh process.
        // Renderer A's stale ID 1 from the dead process MUST NOT grant access to Renderer B's new decoder ID 1!
        proxy.backend.simulate_crash();
        let b_new_id = match MediaResponse::from_bytes(
            &proxy.forward_for_renderer(renderer_b, &MediaRequest::VideoOpen { codec: 0, config: vec![] }.to_bytes()),
        )
        .unwrap()
        {
            MediaResponse::Opened(Ok(id)) => id,
            other => panic!("expected respawned open to succeed: {other:?}"),
        };
        assert_eq!(b_new_id, 1, "fresh mock process restarts decoder IDs at 1");
        assert_eq!(a_ids[0], (true, 1), "Renderer A previously owned ID 1 before crash");

        let stale_attack = proxy.forward_for_renderer(renderer_a, &MediaRequest::VideoFinish { decoder_id: 1 }.to_bytes());
        assert!(
            matches!(MediaResponse::from_bytes(&stale_attack), Ok(MediaResponse::VideoFrames(Err(_)))),
            "stale pre-crash decoder ID must never alias another renderer's post-respawn decoder"
        );
    }
}
