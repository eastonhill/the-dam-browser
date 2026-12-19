//! H.264 and AAC through the operating system's decoders.
//!
//! SlopBrowse decodes VP8, VP9, Opus and Vorbis itself (`slop_media`).
//! H.264 and AAC are patent-encumbered and large, so for now they are left
//! to what the system already has, the way TLS is left to `rustls`: the
//! decoders sit behind the traits of [`slop_media::codec`], and home-grown
//! ones can take their place later without `media.rs` or `mse.rs` changing.
//!
//! On Linux the system decoder is FFmpeg's libavcodec, loaded at run time
//! (`dlopen`): the browser builds and starts without it, and then answers
//! "no" to `canPlayType`/`isTypeSupported` for `avc1` and `mp4a`, as it
//! did before. On Windows they are the Media Foundation decoder transforms
//! that come with the system (`sysdec_windows.rs`). `SLOP_NO_SYSTEM_CODECS=1`
//! turns the system decoders off. macOS has no backend yet.
//!
//! # The FFmpeg interface used
//!
//! Only the send/receive decoding API (`avcodec_send_packet`,
//! `avcodec_receive_frame`, libavcodec/avcodec.h) and the option API
//! (`av_opt_set_int`, `av_opt_get_int`, libavutil/opt.h). FFmpeg's structs
//! are not declared here; the few fields read or written are at the start
//! of `AVPacket`, `AVFrame` and `AVCodecParameters`, which sit at the same
//! byte offsets on 64-bit Linux across libavcodec 59, 60, 61 and 62
//! (FFmpeg 5.1 to 8.x: in libavutil 60 `AVFrame.key_frame` was removed,
//! shifting `pict_type`/`sample_aspect_ratio` down by 4 bytes while
//! 8-byte alignment keeps `pts` at offset 136). `load_version` also checks
//! freshly allocated `AVFrame` and `AVPacket` defaults at runtime before
//! accepting a library. Everything else goes through functions.

use slop_media::codec::{AudioDecoder, CodecProvider, ExternalCodec, VideoDecoder};
#[cfg(target_os = "linux")]
use slop_media::codec::{AacConfig, VideoFrame, VideoPixelFormat, VideoSample};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

static BROKER: OnceLock<Arc<dyn CodecProvider>> = OnceLock::new();
static DISABLED: AtomicBool = AtomicBool::new(false);
static HWDEC_DISABLED: AtomicBool = AtomicBool::new(false);

/// Route system codec decoding (H.264/AAC) through an out-of-process broker so
/// sandboxed renderer processes never `dlopen` `libavcodec` or hardware drivers.
pub fn set_broker(broker: Arc<dyn CodecProvider>) {
    let _ = BROKER.set(broker);
}

/// Disable direct in-process `dlopen("libavcodec")` calls.
#[allow(dead_code)]
pub fn set_disabled(disabled: bool) {
    DISABLED.store(disabled, Ordering::Release);
}

/// Disable hardware decoder probing (e.g. inside a Landlock/seccomp-sealed
/// Linux `--media-process` where `/dev/dri/*` and `/dev/nvidia*` are blocked,
/// avoiding wasted open/fail/replay overhead on every seek or quality switch).
#[allow(dead_code)]
pub fn disable_hwdec() {
    HWDEC_DISABLED.store(true, Ordering::Release);
}

fn direct_codecs_blocked() -> bool {
    DISABLED.load(Ordering::Acquire) || BROKER.get().is_some()
}

/// Whether system codecs are routed over IPC to `--media-process`.
pub fn is_brokered() -> bool {
    BROKER.get().is_some()
}

/// The system's decoders, if this machine has any we can use.
pub fn provider() -> Option<&'static dyn CodecProvider> {
    if DISABLED.load(Ordering::Acquire) {
        return None;
    }
    if let Some(broker) = BROKER.get() {
        return Some(broker.as_ref());
    }
    #[cfg(target_os = "linux")]
    {
        static PROVIDER: OnceLock<Option<ffmpeg::Ffmpeg>> = OnceLock::new();
        PROVIDER
            .get_or_init(|| if std::env::var_os("SLOP_NO_SYSTEM_CODECS").is_some_and(|v| !v.is_empty() && v != "0") { None } else { ffmpeg::Ffmpeg::load() })
            .as_ref()
            .map(|p| p as &dyn CodecProvider)
    }
    #[cfg(windows)]
    {
        static PROVIDER: OnceLock<Option<windows::MediaFoundation>> = OnceLock::new();
        PROVIDER
            .get_or_init(|| if std::env::var_os("SLOP_NO_SYSTEM_CODECS").is_some_and(|v| !v.is_empty() && v != "0") { None } else { windows::MediaFoundation::load() })
            .as_ref()
            .map(|p| p as &dyn CodecProvider)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        None
    }
}

/// Whether the system decodes `codec`.
pub fn supports(codec: ExternalCodec) -> bool {
    // Tests see a machine without system decoders, whatever it has, unless
    // they ask for them: what they expect must not depend on the machine.
    #[cfg(test)]
    if !IN_TEST.with(|on| on.get()) {
        return false;
    }
    provider().is_some_and(|p| p.supports(codec))
}

#[cfg(test)]
thread_local! {
    static IN_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// For a test of the system decoders: offer them on this thread from now
/// on. False when the machine has none (the test then has nothing to do).
#[cfg(test)]
pub fn use_in_test() -> bool {
    IN_TEST.with(|on| on.set(true));
    supports(ExternalCodec::H264) && supports(ExternalCodec::Aac)
}

/// A system H.264 decoder for this `avcC` record.
pub fn video(config: &[u8]) -> Result<Box<dyn VideoDecoder>, String> {
    provider().ok_or("no system H.264 decoder")?.video(ExternalCodec::H264, config)
}

/// A system AAC decoder for this `AudioSpecificConfig`.
pub fn audio(config: &[u8]) -> Result<Box<dyn AudioDecoder>, String> {
    provider().ok_or("no system AAC decoder")?.audio(ExternalCodec::Aac, config)
}

/// Optional hardware-accelerated VP9 decoder (`vp9_cuvid` / `vp9_qsv` / `vp9_v4l2m2m`)
/// when GPU hardware video decoding is active. Returns `None` if unavailable or
/// disabled by `SLOP_NO_HWDEC` / `SLOP_NO_GPU`, so `media.rs` uses built-in VP9.
pub fn hw_vp9() -> Option<Box<dyn VideoDecoder>> {
    if direct_codecs_blocked() {
        return None;
    }
    #[cfg(test)]
    if !IN_TEST.with(|on| on.get()) {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("SLOP_NO_SYSTEM_CODECS").is_some_and(|v| !v.is_empty() && v != "0") {
            return None;
        }
        ffmpeg::open_hw_vp9()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Optional hardware-accelerated VP8 decoder (`vp8_cuvid` / `vp8_qsv` / `vp8_v4l2m2m`)
/// when GPU hardware video decoding is active.
pub fn hw_vp8() -> Option<Box<dyn VideoDecoder>> {
    if direct_codecs_blocked() {
        return None;
    }
    #[cfg(test)]
    if !IN_TEST.with(|on| on.get()) {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("SLOP_NO_SYSTEM_CODECS").is_some_and(|v| !v.is_empty() && v != "0") {
            return None;
        }
        ffmpeg::open_hw_vp8()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Whether the system can decode AV1 (hardware `av1_cuvid`/`av1_qsv` or software `libdav1d`/`av1`).
pub fn supports_av1() -> bool {
    if direct_codecs_blocked() {
        return false;
    }
    #[cfg(test)]
    if !IN_TEST.with(|on| on.get()) {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("SLOP_NO_SYSTEM_CODECS").is_some_and(|v| !v.is_empty() && v != "0") {
            return false;
        }
        ffmpeg::supports_av1()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Whether the system can decode HEVC / H.265 (hardware `hevc_cuvid`/`hevc_qsv`/`hevc_v4l2m2m` or software `hevc`).
pub fn supports_hevc() -> bool {
    if direct_codecs_blocked() {
        return false;
    }
    #[cfg(test)]
    if !IN_TEST.with(|on| on.get()) {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("SLOP_NO_SYSTEM_CODECS").is_some_and(|v| !v.is_empty() && v != "0") {
            return false;
        }
        ffmpeg::supports_hevc()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Open an AV1 video decoder (hardware `av1_cuvid`/`av1_qsv` first, with transparent fallback to `libdav1d`/`av1`).
pub fn av1() -> Result<Box<dyn VideoDecoder>, String> {
    if direct_codecs_blocked() {
        return Err("direct system codecs disabled in sandboxed renderer".into());
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("SLOP_NO_SYSTEM_CODECS").is_some_and(|v| !v.is_empty() && v != "0") {
            return Err("system codecs disabled".into());
        }
        ffmpeg::open_av1()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err("no system AV1 decoder".into())
    }
}

/// Open an HEVC / H.265 video decoder for this `hvcC` record (hardware `hevc_cuvid`/`hevc_qsv`/`hevc_v4l2m2m` first,
/// with transparent fallback to software `hevc`).
pub fn hevc(config: &[u8]) -> Result<Box<dyn VideoDecoder>, String> {
    if direct_codecs_blocked() {
        return Err("direct system codecs disabled in sandboxed renderer".into());
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("SLOP_NO_SYSTEM_CODECS").is_some_and(|v| !v.is_empty() && v != "0") {
            return Err("system codecs disabled".into());
        }
        ffmpeg::open_hevc(config)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = config;
        Err("no system HEVC decoder".into())
    }
}

#[cfg(windows)]
#[path = "sysdec_windows.rs"]
mod windows;

#[cfg(target_os = "linux")]
mod ffmpeg {
    use super::*;
    use std::ffi::{CStr, c_char, c_int, c_void};

    // dlfcn.h (in glibc itself since 2.34).
    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }
    const RTLD_NOW: c_int = 2;

    /// libavcodec and the libavutil that goes with it (FFmpeg 8, 7, 6, 5.1).
    const VERSIONS: [(&CStr, &CStr, u32); 4] = [
        (c"libavcodec.so.62", c"libavutil.so.60", 62),
        (c"libavcodec.so.61", c"libavutil.so.59", 61),
        (c"libavcodec.so.60", c"libavutil.so.58", 60),
        (c"libavcodec.so.59", c"libavutil.so.57", 59),
    ];

    /// `AV_CODEC_ID_H264`, `AV_CODEC_ID_HEVC`, `AV_CODEC_ID_AV1`, `AV_CODEC_ID_AAC` (libavcodec/codec_id.h).
    const CODEC_H264: c_int = 27;
    const CODEC_HEVC: c_int = 173;
    const CODEC_AV1: c_int = 226;
    const CODEC_AAC: c_int = 0x15000 + 2;
    /// `AVMEDIA_TYPE_VIDEO`, `AVMEDIA_TYPE_AUDIO`.
    const TYPE_VIDEO: c_int = 0;
    const TYPE_AUDIO: c_int = 1;
    /// `AVERROR(EAGAIN)`: give more input, or take the output first.
    const AGAIN: c_int = -11;
    /// `AV_INPUT_BUFFER_PADDING_SIZE`: zero bytes decoders may read past
    /// the end of their input.
    const PADDING: usize = 64;
    /// `AV_NOPTS_VALUE`.
    const NO_PTS: i64 = i64::MIN;
    /// `AV_PKT_FLAG_KEY`.
    const PACKET_KEY: c_int = 1;
    /// `AV_LOG_FATAL`: FFmpeg writes its warnings to stderr otherwise.
    const LOG_FATAL: c_int = 8;

    // Field offsets (see the module documentation).
    /// `AVPacket`: `pts`, `dts`, `data`, `size`, `flags`.
    const PACKET_PTS: usize = 8;
    const PACKET_DTS: usize = 16;
    const PACKET_DATA: usize = 24;
    const PACKET_SIZE: usize = 32;
    const PACKET_FLAGS: usize = 40;
    /// `AVFrame`: `data[8]`, `linesize[8]`, `extended_data`, `width`,
    /// `height`, `nb_samples`, `format`, and `pts`.
    const FRAME_LINESIZE: usize = 64;
    const FRAME_EXTENDED_DATA: usize = 96;
    const FRAME_WIDTH: usize = 104;
    const FRAME_HEIGHT: usize = 108;
    const FRAME_SAMPLES: usize = 112;
    const FRAME_FORMAT: usize = 116;
    const FRAME_PTS: usize = 136;
    /// `AVCodecParameters`: `codec_type`, `codec_id`, `extradata`, `extradata_size`.
    const PAR_TYPE: usize = 0;
    const PAR_ID: usize = 4;
    const PAR_EXTRADATA: usize = 16;
    const PAR_EXTRADATA_SIZE: usize = 24;

    /// `AVChannelLayout` (libavutil/channel_layout.h): only the count is read.
    #[repr(C)]
    struct ChannelLayout {
        order: c_int,
        nb_channels: c_int,
        mask: u64,
        opaque: *mut c_void,
    }

    #[derive(Clone, Copy)]
    struct Api {
        find_decoder: unsafe extern "C" fn(c_int) -> *const c_void,
        find_decoder_by_name: Option<unsafe extern "C" fn(*const c_char) -> *const c_void>,
        alloc_context: unsafe extern "C" fn(*const c_void) -> *mut c_void,
        free_context: unsafe extern "C" fn(*mut *mut c_void),
        parameters_alloc: unsafe extern "C" fn() -> *mut c_void,
        parameters_free: unsafe extern "C" fn(*mut *mut c_void),
        parameters_to_context: unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int,
        open: unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void) -> c_int,
        packet_alloc: unsafe extern "C" fn() -> *mut c_void,
        packet_free: unsafe extern "C" fn(*mut *mut c_void),
        send_packet: unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int,
        receive_frame: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
        frame_alloc: unsafe extern "C" fn() -> *mut c_void,
        frame_free: unsafe extern "C" fn(*mut *mut c_void),
        frame_unref: unsafe extern "C" fn(*mut c_void),
        malloc: unsafe extern "C" fn(usize) -> *mut c_void,
        opt_set_int: unsafe extern "C" fn(*mut c_void, *const c_char, i64, c_int) -> c_int,
        opt_get_int: unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut i64) -> c_int,
        /// Since libavutil 57.24; the older `ac` option covers the rest.
        opt_get_chlayout: Option<unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut ChannelLayout) -> c_int>,
        /// Transfers a hardware-surface `AVFrame` (VA-API / CUDA / QSV / DRM_PRIME) to software `NV12`/`YUV420P`.
        hwframe_transfer_data: Option<unsafe extern "C" fn(*mut c_void, *const c_void, c_int) -> c_int>,
    }

    pub struct Ffmpeg {
        api: Api,
        h264: bool,
        aac: bool,
    }

    impl Ffmpeg {
        pub fn load() -> Option<Ffmpeg> {
            VERSIONS.iter().find_map(|&(codec, util, major)| Self::load_version(codec, util, major))
        }

        fn load_version(codec: &CStr, util: &CStr, major: u32) -> Option<Ffmpeg> {
            // SAFETY: NUL-terminated names. The handles are never closed:
            // the libraries stay loaded for the life of the process.
            let (util, codec) = unsafe { (dlopen(util.as_ptr(), RTLD_NOW), dlopen(codec.as_ptr(), RTLD_NOW)) };
            if util.is_null() || codec.is_null() {
                return None;
            }
            let sym = |lib: *mut c_void, name: &CStr| -> Option<*mut c_void> {
                // SAFETY: a live library handle and a NUL-terminated name.
                let p = unsafe { dlsym(lib, name.as_ptr()) };
                (!p.is_null()).then_some(p)
            };
            // SAFETY: each symbol has the C signature it is given here
            // (libavcodec/avcodec.h, packet.h, codec_par.h; libavutil/frame.h, mem.h, opt.h, log.h).
            unsafe {
                use std::mem::transmute as t;
                let version: unsafe extern "C" fn() -> u32 = t(sym(codec, c"avcodec_version")?);
                if version() >> 16 != major {
                    return None;
                }
                let set_level: unsafe extern "C" fn(c_int) = t(sym(util, c"av_log_set_level")?);
                set_level(LOG_FATAL);
                let api = Api {
                    find_decoder: t(sym(codec, c"avcodec_find_decoder")?),
                    find_decoder_by_name: sym(codec, c"avcodec_find_decoder_by_name").map(|p| t(p)),
                    alloc_context: t(sym(codec, c"avcodec_alloc_context3")?),
                    free_context: t(sym(codec, c"avcodec_free_context")?),
                    parameters_alloc: t(sym(codec, c"avcodec_parameters_alloc")?),
                    parameters_free: t(sym(codec, c"avcodec_parameters_free")?),
                    parameters_to_context: t(sym(codec, c"avcodec_parameters_to_context")?),
                    open: t(sym(codec, c"avcodec_open2")?),
                    packet_alloc: t(sym(codec, c"av_packet_alloc")?),
                    packet_free: t(sym(codec, c"av_packet_free")?),
                    send_packet: t(sym(codec, c"avcodec_send_packet")?),
                    receive_frame: t(sym(codec, c"avcodec_receive_frame")?),
                    frame_alloc: t(sym(util, c"av_frame_alloc")?),
                    frame_free: t(sym(util, c"av_frame_free")?),
                    frame_unref: t(sym(util, c"av_frame_unref")?),
                    malloc: t(sym(util, c"av_malloc")?),
                    opt_set_int: t(sym(util, c"av_opt_set_int")?),
                    opt_get_int: t(sym(util, c"av_opt_get_int")?),
                    opt_get_chlayout: sym(util, c"av_opt_get_chlayout").map(|p| t(p)),
                    hwframe_transfer_data: sym(util, c"av_hwframe_transfer_data").map(|p| t(p)),
                };
                // Verify struct field offsets against freshly allocated FFmpeg
                // defaults (`av_frame_alloc` sets format=-1, pts=AV_NOPTS_VALUE;
                // `av_packet_alloc` sets pts=dts=AV_NOPTS_VALUE, data=NULL, size=0).
                if !Self::verify_abi(&api) {
                    return None;
                }
                let (h264, aac) = (!(api.find_decoder)(CODEC_H264).is_null(), !(api.find_decoder)(CODEC_AAC).is_null());
                Some(Ffmpeg { api, h264, aac })
            }
        }

        unsafe fn verify_abi(api: &Api) -> bool {
            if !cfg!(target_pointer_width = "64") {
                return false;
            }
            unsafe {
                let mut frame = (api.frame_alloc)();
                if frame.is_null() {
                    return false;
                }
                let frame_ok = frame.byte_add(FRAME_WIDTH).cast::<c_int>().read() == 0
                    && frame.byte_add(FRAME_HEIGHT).cast::<c_int>().read() == 0
                    && frame.byte_add(FRAME_SAMPLES).cast::<c_int>().read() == 0
                    && frame.byte_add(FRAME_FORMAT).cast::<c_int>().read() == -1
                    && frame.byte_add(FRAME_PTS).cast::<i64>().read() == NO_PTS;
                (api.frame_free)(&mut frame);
                if !frame_ok {
                    return false;
                }
                let mut pkt = (api.packet_alloc)();
                if pkt.is_null() {
                    return false;
                }
                let pkt_ok = pkt.byte_add(PACKET_PTS).cast::<i64>().read() == NO_PTS
                    && pkt.byte_add(PACKET_DTS).cast::<i64>().read() == NO_PTS
                    && pkt.byte_add(PACKET_DATA).cast::<*const u8>().read().is_null()
                    && pkt.byte_add(PACKET_SIZE).cast::<c_int>().read() == 0
                    && pkt.byte_add(PACKET_FLAGS).cast::<c_int>().read() == 0;
                (api.packet_free)(&mut pkt);
                pkt_ok
            }
        }
    }

    fn hw_disabled() -> bool {
        HWDEC_DISABLED.load(Ordering::Acquire)
            || std::env::var_os("SLOP_NO_HWDEC").is_some_and(|v| !v.is_empty() && v != "0")
            || slop_gpu::GpuRenderer::disabled_by_env()
    }

    fn debug_hwdec() -> bool {
        std::env::var_os("SLOP_DEBUG_GPU").is_some_and(|v| !v.is_empty() && v != "0")
    }

    static API_CACHE: std::sync::OnceLock<Option<Api>> = std::sync::OnceLock::new();

    fn cached_api() -> Option<Api> {
        *API_CACHE.get_or_init(|| Ffmpeg::load().map(|f| f.api))
    }

    pub fn open_hw_vp9() -> Option<Box<dyn VideoDecoder>> {
        if hw_disabled() {
            return None;
        }
        let api = cached_api()?;
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4)) as i64;
        for name in [c"vp9_cuvid", c"vp9_qsv", c"vp9_v4l2m2m"] {
            if let Ok(core) = Core::open_named_no_config(api, name, 1) {
                if debug_hwdec() {
                    eprintln!("[hwdec] opened {} for VP9", name.to_string_lossy());
                }
                return Some(Box::new(Video {
                    core,
                    api,
                    config: Vec::new(),
                    fallback_name: Some(c"vp9"),
                    fallback_codec_id: 0,
                    threads,
                    hw_active: true,
                    hw_confirmed: false,
                    pending: Vec::new(),
                }));
            }
        }
        None
    }

    pub fn open_hw_vp8() -> Option<Box<dyn VideoDecoder>> {
        if hw_disabled() {
            return None;
        }
        let api = cached_api()?;
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4)) as i64;
        for name in [c"vp8_cuvid", c"vp8_qsv", c"vp8_v4l2m2m"] {
            if let Ok(core) = Core::open_named_no_config(api, name, 1) {
                if debug_hwdec() {
                    eprintln!("[hwdec] opened {} for VP8", name.to_string_lossy());
                }
                return Some(Box::new(Video {
                    core,
                    api,
                    config: Vec::new(),
                    fallback_name: Some(c"vp8"),
                    fallback_codec_id: 0,
                    threads,
                    hw_active: true,
                    hw_confirmed: false,
                    pending: Vec::new(),
                }));
            }
        }
        None
    }

    pub fn supports_av1() -> bool {
        let Some(api) = cached_api() else { return false };
        unsafe {
            if !(api.find_decoder)(CODEC_AV1).is_null() {
                return true;
            }
            if let Some(find) = api.find_decoder_by_name {
                for name in [c"av1_cuvid", c"av1_qsv", c"libdav1d", c"av1"] {
                    if !find(name.as_ptr()).is_null() {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub fn supports_hevc() -> bool {
        let Some(api) = cached_api() else { return false };
        unsafe {
            if !(api.find_decoder)(CODEC_HEVC).is_null() {
                return true;
            }
            if let Some(find) = api.find_decoder_by_name {
                for name in [c"hevc_cuvid", c"hevc_qsv", c"hevc_v4l2m2m", c"hevc"] {
                    if !find(name.as_ptr()).is_null() {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub fn open_av1() -> Result<Box<dyn VideoDecoder>, String> {
        let api = cached_api().ok_or("no system AV1 decoder")?;
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4)) as i64;
        let sw_name = api.find_decoder_by_name.and_then(|find| {
            [c"libdav1d", c"av1"].into_iter().find(|n| unsafe { !find(n.as_ptr()).is_null() })
        });
        if !hw_disabled() {
            for name in [c"av1_cuvid", c"av1_qsv"] {
                if let Ok(core) = Core::open_named_no_config(api, name, 1) {
                    if debug_hwdec() {
                        eprintln!("[hwdec] opened {} for AV1", name.to_string_lossy());
                    }
                    return Ok(Box::new(Video {
                        core,
                        api,
                        config: Vec::new(),
                        fallback_name: sw_name,
                        fallback_codec_id: CODEC_AV1,
                        threads,
                        hw_active: true,
                        hw_confirmed: false,
                        pending: Vec::new(),
                    }));
                }
            }
        }
        let core = match sw_name {
            Some(name) => Core::open_named_no_config(api, name, threads)?,
            None => Core::open(api, CODEC_AV1, TYPE_VIDEO, &[], threads)?,
        };
        Ok(Box::new(Video {
            core,
            api,
            config: Vec::new(),
            fallback_name: sw_name,
            fallback_codec_id: CODEC_AV1,
            threads,
            hw_active: false,
            hw_confirmed: true,
            pending: Vec::new(),
        }))
    }

    pub fn open_hevc(config: &[u8]) -> Result<Box<dyn VideoDecoder>, String> {
        let api = cached_api().ok_or("no system HEVC decoder")?;
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4)) as i64;
        if !hw_disabled() {
            for name in [c"hevc_cuvid", c"hevc_qsv", c"hevc_v4l2m2m"] {
                if let Ok(core) = Core::open_named(api, name, CODEC_HEVC, TYPE_VIDEO, config, 1) {
                    if debug_hwdec() {
                        eprintln!("[hwdec] opened {} for HEVC", name.to_string_lossy());
                    }
                    return Ok(Box::new(Video {
                        core,
                        api,
                        config: config.to_vec(),
                        fallback_name: Some(c"hevc"),
                        fallback_codec_id: CODEC_HEVC,
                        threads,
                        hw_active: true,
                        hw_confirmed: false,
                        pending: Vec::new(),
                    }));
                }
            }
        }
        let core = Core::open(api, CODEC_HEVC, TYPE_VIDEO, config, threads)?;
        Ok(Box::new(Video {
            core,
            api,
            config: config.to_vec(),
            fallback_name: Some(c"hevc"),
            fallback_codec_id: CODEC_HEVC,
            threads,
            hw_active: false,
            hw_confirmed: true,
            pending: Vec::new(),
        }))
    }

    impl CodecProvider for Ffmpeg {
        fn supports(&self, codec: ExternalCodec) -> bool {
            match codec {
                ExternalCodec::H264 => self.h264,
                ExternalCodec::Aac => self.aac,
            }
        }

        fn video(&self, codec: ExternalCodec, config: &[u8]) -> Result<Box<dyn VideoDecoder>, String> {
            if codec != ExternalCodec::H264 {
                return Err("not a video codec".into());
            }
            let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4)) as i64;
            let hw_off = hw_disabled();
            let debug = debug_hwdec();

            // Probe hardware-accelerated H.264 decoders (NVIDIA NVDEC, Intel QSV, Linux V4L2 M2M)
            // before falling back to multithreaded software `h264`.
            if !hw_off {
                for name in [c"h264_cuvid", c"h264_qsv", c"h264_v4l2m2m"] {
                    if let Ok(core) = Core::open_named(self.api, name, CODEC_H264, TYPE_VIDEO, config, 1) {
                        if debug {
                            eprintln!("[hwdec] opened {} for H.264", name.to_string_lossy());
                        }
                        return Ok(Box::new(Video {
                            core,
                            api: self.api,
                            config: config.to_vec(),
                            fallback_name: None,
                            fallback_codec_id: CODEC_H264,
                            threads,
                            hw_active: true,
                            hw_confirmed: false,
                            pending: Vec::new(),
                        }));
                    }
                }
            }
            if debug {
                eprintln!("[hwdec] using software h264 ({threads} threads)");
            }
            Ok(Box::new(Video {
                core: Core::open(self.api, CODEC_H264, TYPE_VIDEO, config, threads)?,
                api: self.api,
                config: config.to_vec(),
                fallback_name: None,
                fallback_codec_id: CODEC_H264,
                threads,
                hw_active: false,
                hw_confirmed: true,
                pending: Vec::new(),
            }))
        }

        fn audio(&self, codec: ExternalCodec, config: &[u8]) -> Result<Box<dyn AudioDecoder>, String> {
            if codec != ExternalCodec::Aac {
                return Err("not an audio codec".into());
            }
            let wanted = AacConfig::parse(config).ok_or("AudioSpecificConfig not understood")?;
            let normalized = AacConfig::strip_same_rate_sbr(config);
            let extradata = normalized.as_deref().unwrap_or(config);
            Ok(Box::new(Audio { core: Core::open(self.api, CODEC_AAC, TYPE_AUDIO, extradata, 1)?, rate: wanted.sample_rate, channels: wanted.channels, actual: None }))
        }
    }

    /// An open decoder with the packet and frame it works through.
    struct Core {
        api: Api,
        context: *mut c_void,
        packet: *mut c_void,
        frame: *mut c_void,
        /// Staging software frame for `av_hwframe_transfer_data` when a HW
        /// decoder outputs a hardware surface pixel format (VA-API/CUDA/QSV).
        sw_frame: *mut c_void,
        /// The sample being decoded, with the padding decoders need.
        input: Vec<u8>,
    }

    // SAFETY: an FFmpeg decoder may be used from any one thread at a time,
    // and `Core` is only reached through `&mut`.
    unsafe impl Send for Core {}

    impl Drop for Core {
        fn drop(&mut self) {
            // SAFETY: each pointer is live or null, and freed once; the
            // free functions take null.
            unsafe {
                (self.api.frame_free)(&mut self.sw_frame);
                (self.api.frame_free)(&mut self.frame);
                (self.api.packet_free)(&mut self.packet);
                (self.api.free_context)(&mut self.context);
            }
        }
    }

    impl Core {
        fn open(api: Api, id: c_int, kind: c_int, config: &[u8], threads: i64) -> Result<Core, String> {
            let codec = unsafe { (api.find_decoder)(id) };
            Self::open_codec(api, codec, id, kind, config, threads)
        }

        fn open_named(api: Api, name: &CStr, id: c_int, kind: c_int, config: &[u8], threads: i64) -> Result<Core, String> {
            let find = api.find_decoder_by_name.ok_or_else(|| "avcodec_find_decoder_by_name unavailable".to_string())?;
            let codec = unsafe { find(name.as_ptr()) };
            if codec.is_null() {
                return Err(format!("decoder {} not available", name.to_string_lossy()));
            }
            Self::open_codec(api, codec, id, kind, config, threads)
        }

        fn open_named_no_config(api: Api, name: &CStr, threads: i64) -> Result<Core, String> {
            let find = api.find_decoder_by_name.ok_or_else(|| "avcodec_find_decoder_by_name unavailable".to_string())?;
            unsafe {
                let codec = find(name.as_ptr());
                if codec.is_null() {
                    return Err(format!("decoder {} not available", name.to_string_lossy()));
                }
                let core = Core {
                    api,
                    context: (api.alloc_context)(codec),
                    packet: (api.packet_alloc)(),
                    frame: (api.frame_alloc)(),
                    sw_frame: (api.frame_alloc)(),
                    input: Vec::new(),
                };
                if core.context.is_null() || core.packet.is_null() || core.frame.is_null() || core.sw_frame.is_null() {
                    return Err("out of memory".into());
                }
                (api.opt_set_int)(core.context, c"threads".as_ptr(), threads, 0);
                let opened = (api.open)(core.context, codec, std::ptr::null_mut());
                if opened < 0 {
                    return Err(format!("avcodec_open2: {opened}"));
                }
                Ok(core)
            }
        }

        fn open_codec(api: Api, codec: *const c_void, id: c_int, kind: c_int, config: &[u8], threads: i64) -> Result<Core, String> {
            // SAFETY: the calls follow the documented decoder set-up; every
            // pointer is checked, and `Core`'s drop frees what was made.
            unsafe {
                if codec.is_null() {
                    return Err("the system has no decoder for this codec".into());
                }
                let core = Core {
                    api,
                    context: (api.alloc_context)(codec),
                    packet: (api.packet_alloc)(),
                    frame: (api.frame_alloc)(),
                    sw_frame: (api.frame_alloc)(),
                    input: Vec::new(),
                };
                if core.context.is_null() || core.packet.is_null() || core.frame.is_null() || core.sw_frame.is_null() {
                    return Err("out of memory".into());
                }
                // The codec configuration goes in as `extradata`, which the
                // parameters own (allocated by FFmpeg's allocator, padded).
                let mut par = (api.parameters_alloc)();
                let extradata = (api.malloc)(config.len() + PADDING).cast::<u8>();
                if par.is_null() || extradata.is_null() {
                    return Err("out of memory".into());
                }
                std::ptr::copy_nonoverlapping(config.as_ptr(), extradata, config.len());
                std::ptr::write_bytes(extradata.add(config.len()), 0, PADDING);
                par.byte_add(PAR_TYPE).cast::<c_int>().write(kind);
                par.byte_add(PAR_ID).cast::<c_int>().write(id);
                par.byte_add(PAR_EXTRADATA).cast::<*mut u8>().write(extradata);
                par.byte_add(PAR_EXTRADATA_SIZE).cast::<c_int>().write(config.len() as c_int);
                let copied = (api.parameters_to_context)(core.context, par);
                (api.parameters_free)(&mut par);
                if copied < 0 {
                    return Err(format!("avcodec_parameters_to_context: {copied}"));
                }
                (api.opt_set_int)(core.context, c"threads".as_ptr(), threads, 0);
                let opened = (api.open)(core.context, codec, std::ptr::null_mut());
                if opened < 0 {
                    return Err(format!("avcodec_open2: {opened}"));
                }
                Ok(core)
            }
        }

        /// Give the decoder a sample (`None`: no more follow) and call
        /// `each` for every frame that comes out.
        fn decode(&mut self, sample: Option<(&[u8], i64, i64, bool)>, mut each: impl FnMut(*const c_void) -> Result<(), String>) -> Result<(), String> {
            let api = self.api;
            // SAFETY: live context, packet and frame; the packet's data
            // points at `self.input`, which outlives the calls (the decoder
            // copies a packet that is not reference counted).
            unsafe {
                let packet = match sample {
                    Some((data, pts, dts, key)) => {
                        self.input.clear();
                        self.input.extend_from_slice(data);
                        self.input.resize(data.len() + PADDING, 0);
                        self.packet.byte_add(PACKET_PTS).cast::<i64>().write(pts);
                        self.packet.byte_add(PACKET_DTS).cast::<i64>().write(dts);
                        self.packet.byte_add(PACKET_DATA).cast::<*const u8>().write(self.input.as_ptr());
                        self.packet.byte_add(PACKET_SIZE).cast::<c_int>().write(data.len() as c_int);
                        self.packet.byte_add(PACKET_FLAGS).cast::<c_int>().write(if key { PACKET_KEY } else { 0 });
                        self.packet.cast_const()
                    }
                    None => std::ptr::null(),
                };
                let mut sent = (api.send_packet)(self.context, packet);
                let mut result = Ok(());
                loop {
                    // Take what is ready; then, if the decoder was full, the sample again.
                    loop {
                        let got = (api.receive_frame)(self.context, self.frame);
                        if got < 0 {
                            break;
                        }
                        if result.is_ok() {
                            result = each(self.frame);
                        }
                        (api.frame_unref)(self.frame);
                    }
                    if sent != AGAIN {
                        break;
                    }
                    sent = (api.send_packet)(self.context, packet);
                    if sent == AGAIN {
                        break;
                    }
                }
                if sent < 0 && sent != AGAIN && sample.is_some() {
                    return Err(format!("the decoder refused the sample ({sent})"));
                }
                result
            }
        }

        fn option(&mut self, name: &CStr) -> Option<i64> {
            let mut value = 0i64;
            // SAFETY: a live context, a NUL-terminated name, a valid out-pointer.
            (unsafe { (self.api.opt_get_int)(self.context, name.as_ptr(), 0, &mut value) } >= 0).then_some(value)
        }
    }

    /// Seconds to the microsecond ticks packets and frames are stamped with.
    fn ticks(seconds: f64) -> i64 {
        (seconds * 1e6).round() as i64
    }

    struct Video {
        core: Core,
        api: Api,
        config: Vec<u8>,
        /// Software fallback decoder name (`Some(c"vp9")` / `Some(c"vp8")` / `Some(c"hevc")` / `Some(c"libdav1d")`, or `None` to look up by `fallback_codec_id`).
        fallback_name: Option<&'static CStr>,
        fallback_codec_id: c_int,
        threads: i64,
        hw_active: bool,
        hw_confirmed: bool,
        /// Initial samples buffered until the HW decoder yields its first valid
        /// frame, so any unsupported profile/size transparently replays on CPU.
        pending: Vec<(Vec<u8>, f64, f64, bool)>,
    }

    impl Video {
        /// Copy a decoded picture out of an `AVFrame`.
        /// Supports planar `YUV420P` (0), `YUVJ420P` (12), semi-planar
        /// `NV12` (23), and automatic `av_hwframe_transfer_data` for HW
        /// surface frames (VA-API / CUDA / QSV / DRM_PRIME).
        ///
        /// SAFETY: `frame` is a frame `avcodec_receive_frame` just filled.
        unsafe fn picture(api: Api, frame: *const c_void, sw_frame: *mut c_void, fallback_pts: f64) -> Result<VideoFrame, String> {
            unsafe {
                let mut src = frame;
                let mut transferred = false;
                let fmt = frame.byte_add(FRAME_FORMAT).cast::<c_int>().read();
                if fmt != 0
                    && fmt != 12
                    && fmt != 23
                    && let Some(transfer) = api.hwframe_transfer_data
                    && !sw_frame.is_null()
                    && transfer(sw_frame, frame, 0) >= 0
                {
                    src = sw_frame.cast_const();
                    transferred = true;
                }

                let res = Self::copy_sw_picture(src, frame, fallback_pts);
                if transferred {
                    (api.frame_unref)(sw_frame);
                }
                res
            }
        }

        unsafe fn copy_sw_picture(frame: *const c_void, pts_frame: *const c_void, fallback_pts: f64) -> Result<VideoFrame, String> {
            unsafe {
                let field = |at: usize| frame.byte_add(at).cast::<c_int>().read();
                let (width, height, format) = (field(FRAME_WIDTH), field(FRAME_HEIGHT), field(FRAME_FORMAT));
                // AV_PIX_FMT_YUV420P (0), AV_PIX_FMT_YUVJ420P (12), AV_PIX_FMT_NV12 (23).
                if format != 0 && format != 12 && format != 23 {
                    return Err(format!("pixel format {format} not supported (only 8-bit 4:2:0 / NV12)"));
                }
                if width <= 0 || height <= 0 {
                    return Err("empty picture".into());
                }
                let (width, height) = (width as usize, height as usize);
                let plane = |i: usize, rows: usize, least: usize| -> Result<(Vec<u8>, usize), String> {
                    let data = frame.byte_add(8 * i).cast::<*const u8>().read();
                    let stride = frame.byte_add(FRAME_LINESIZE + 4 * i).cast::<c_int>().read();
                    if data.is_null() || stride < least as c_int {
                        return Err("picture plane missing".into());
                    }
                    let stride = stride as usize;
                    Ok((std::slice::from_raw_parts(data, stride * (rows - 1) + least).to_vec(), stride))
                };
                let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
                let pts_raw = pts_frame.byte_add(FRAME_PTS).cast::<i64>().read();
                let pts = if pts_raw == NO_PTS { fallback_pts } else { pts_raw as f64 / 1e6 };
                if format == 23 {
                    let (y, ys) = plane(0, height, width)?;
                    let (uv, uvs) = plane(1, ch, cw * 2)?;
                    return Ok(VideoFrame {
                        pts,
                        width,
                        height,
                        format: VideoPixelFormat::Nv12,
                        planes: [y, uv, Vec::new()],
                        strides: [ys, uvs, 0],
                    });
                }
                let (y, ys) = plane(0, height, width)?;
                let (u, us) = plane(1, ch, cw)?;
                let (v, vs) = plane(2, ch, cw)?;
                Ok(VideoFrame {
                    pts,
                    width,
                    height,
                    format: VideoPixelFormat::Yuv420p,
                    planes: [y, u, v],
                    strides: [ys, us, vs],
                })
            }
        }

        fn fallback_to_software(&mut self) -> Result<Vec<VideoFrame>, String> {
            if debug_hwdec() {
                eprintln!("[hwdec] hardware decode failed on stream; falling back to software decoder");
            }
            self.core = match (self.fallback_name, self.config.is_empty()) {
                (Some(name), true) => Core::open_named_no_config(self.api, name, self.threads)?,
                (Some(name), false) => Core::open_named(self.api, name, self.fallback_codec_id, TYPE_VIDEO, &self.config, self.threads)?,
                (None, _) => Core::open(self.api, self.fallback_codec_id, TYPE_VIDEO, &self.config, self.threads)?,
            };
            self.hw_active = false;
            self.hw_confirmed = true;
            let replay = std::mem::take(&mut self.pending);
            let mut out = Vec::new();
            let api = self.api;
            let sw = self.core.sw_frame;
            for (data, pts, dts, keyframe) in replay {
                self.core.decode(Some((&data, ticks(pts), ticks(dts), keyframe)), |frame| {
                    // SAFETY: a frame the decoder just filled.
                    out.push(unsafe { Video::picture(api, frame, sw, pts) }?);
                    Ok(())
                })?;
            }
            Ok(out)
        }
    }

    impl VideoDecoder for Video {
        fn decode(&mut self, sample: VideoSample<'_>) -> Result<Vec<VideoFrame>, String> {
            if self.hw_active && !self.hw_confirmed && self.pending.len() < 64 {
                self.pending.push((sample.data.to_vec(), sample.pts, sample.dts, sample.keyframe));
            }
            let mut out = Vec::new();
            let api = self.api;
            let sw = self.core.sw_frame;
            let res = self.core.decode(Some((sample.data, ticks(sample.pts), ticks(sample.dts), sample.keyframe)), |frame| {
                // SAFETY: a frame the decoder just filled.
                out.push(unsafe { Video::picture(api, frame, sw, sample.pts) }?);
                Ok(())
            });
            match res {
                Ok(()) => {
                    if !out.is_empty() && self.hw_active && !self.hw_confirmed {
                        self.hw_confirmed = true;
                        self.pending.clear();
                    }
                    Ok(out)
                }
                Err(_) if self.hw_active && !self.hw_confirmed => self.fallback_to_software(),
                Err(e) => Err(e),
            }
        }

        fn finish(&mut self) -> Vec<VideoFrame> {
            let mut out = Vec::new();
            let api = self.api;
            let sw = self.core.sw_frame;
            let _ = self.core.decode(None, |frame| {
                // SAFETY: a frame the decoder just filled.
                out.push(unsafe { Video::picture(api, frame, sw, 0.0) }?);
                Ok(())
            });
            if out.is_empty() && self.hw_active && !self.hw_confirmed && !self.pending.is_empty() {
                if let Ok(mut sw_out) = self.fallback_to_software() {
                    let sw2 = self.core.sw_frame;
                    let _ = self.core.decode(None, |frame| {
                        sw_out.push(unsafe { Video::picture(api, frame, sw2, 0.0) }?);
                        Ok(())
                    });
                    return sw_out;
                }
            }
            out
        }
    }

    struct Audio {
        core: Core,
        /// What the configuration promised, and so what `decode` returns.
        rate: u32,
        channels: u16,
        /// What the decoder really outputs (rate, channels), once known.
        actual: Option<(u32, usize)>,
    }

    impl Audio {
        /// The rate and channel count the decoder says it outputs now.
        fn probe(&mut self) -> (u32, usize) {
            let rate = self.core.option(c"ar").filter(|r| *r > 0).map_or(self.rate, |r| r as u32);
            let mut layout = ChannelLayout { order: 0, nb_channels: 0, mask: 0, opaque: std::ptr::null_mut() };
            // SAFETY: a live context and a valid out-pointer; the layout of
            // an AAC decoder holds no allocation to free.
            let from_layout = self.core.api.opt_get_chlayout.is_some_and(|get| unsafe { get(self.core.context, c"ch_layout".as_ptr(), 0, &mut layout) } >= 0 && layout.nb_channels > 0);
            let channels = if from_layout { layout.nb_channels as usize } else { self.core.option(c"ac").filter(|c| *c > 0).map_or(usize::from(self.channels), |c| c as usize) };
            (rate, channels.clamp(1, 8))
        }
    }

    impl AudioDecoder for Audio {
        fn decode(&mut self, data: &[u8]) -> Result<Vec<f32>, String> {
            // The decoder knows its channels from the configuration; its
            // rate is only certain once it has decoded something (spectral
            // band replication the configuration does not announce doubles it).
            let channels = match self.actual {
                Some((_, channels)) => channels,
                None => self.probe().1,
            };
            let mut planes: Vec<Vec<f32>> = vec![Vec::new(); channels];
            self.core.decode(Some((data, 0, 0, true)), |frame| {
                // SAFETY: a frame the decoder just filled: `extended_data`
                // has one pointer per plane with `nb_samples` samples each
                // (planar formats), or one with `nb_samples * channels`.
                unsafe {
                    let samples = frame.byte_add(FRAME_SAMPLES).cast::<c_int>().read().max(0) as usize;
                    let format = frame.byte_add(FRAME_FORMAT).cast::<c_int>().read();
                    let extended = frame.byte_add(FRAME_EXTENDED_DATA).cast::<*const *const u8>().read();
                    if extended.is_null() {
                        return Err("sound without data".into());
                    }
                    // AV_SAMPLE_FMT_*: S16 1, FLT 3, S16P 6, FLTP 8.
                    for (c, plane) in planes.iter_mut().enumerate() {
                        match format {
                            8 => plane.extend_from_slice(std::slice::from_raw_parts(extended.add(c).read().cast::<f32>(), samples)),
                            6 => plane.extend(std::slice::from_raw_parts(extended.add(c).read().cast::<i16>(), samples).iter().map(|s| f32::from(*s) / 32768.0)),
                            3 => plane.extend(std::slice::from_raw_parts(extended.read().cast::<f32>(), samples * channels).iter().skip(c).step_by(channels)),
                            1 => plane.extend(std::slice::from_raw_parts(extended.read().cast::<i16>(), samples * channels).iter().skip(c).step_by(channels).map(|s| f32::from(*s) / 32768.0)),
                            other => return Err(format!("sample format {other} not supported")),
                        }
                    }
                    Ok(())
                }
            })?;
            let n = planes[0].len();
            if n == 0 {
                return Ok(Vec::new());
            }
            let rate = match self.actual {
                Some((rate, _)) => rate,
                None => {
                    let rate = self.probe().0;
                    self.actual = Some((rate, channels));
                    rate
                }
            };
            // Twice the promised rate: every other sample is kept. A mono
            // decoder for a stereo promise plays on both sides.
            let step = if rate == self.rate * 2 { 2 } else { 1 };
            let wanted = usize::from(self.channels);
            let mut out = Vec::with_capacity(n / step * wanted);
            for i in (0..n).step_by(step) {
                for c in 0..wanted {
                    out.push(planes.get(c).unwrap_or(&planes[0])[i]);
                }
            }
            Ok(out)
        }

        fn sample_rate(&self) -> u32 {
            self.rate
        }

        fn channels(&self) -> u16 {
            self.channels
        }
    }
}
