//! Media Source Extensions: the native side of `MediaSource` and
//! `SourceBuffer` (W3C Media Source Extensions, "MSE" below; the
//! algorithms are named as there).
//!
//! A page creates a [`MediaSource`], attaches it to a media element (with
//! `URL.createObjectURL` or `srcObject`), adds a [`SourceBuffer`] per
//! stream and appends bytes to it: an initialization segment (WebM EBML
//! header, Segment, Info, Tracks; or MP4 `ftyp` + `moov`), then media
//! segments (WebM Clusters; MP4 `moof` + `mdat`). The bytes go through the
//! incremental demuxers of `slop_media` (`webm::Demuxer`, `mp4::Demuxer`),
//! and every coded frame that comes out goes through the "coded frame
//! processing" algorithm: `timestampOffset`, the `segments` and
//! `sequence` modes, discontinuities, the append window, overlapping frames
//! and their dependants, into the track buffer of its track, a
//! [`FrameStore`] that the element's decoding threads read from.
//!
//! The script thread owns everything here; the decoding threads only see
//! the stores. The JavaScript objects (`prelude.js`) keep the attributes,
//! check the arguments, run the asynchronous parts and fire the events;
//! [`MediaSource::events`] holds the `sourceopen`/`sourceended`/
//! `sourceclose` events this side causes, which the script host fires.
//!
//! Simplifications, as the spec allows or as noted: a whole append is
//! parsed in one go when its task runs (no partial "segment parser loop"
//! state visible to script); decode timestamps equal presentation times
//! for VP8, VP9, Opus and Vorbis, which have no reordering; frame durations
//! the container leaves out are worked out from the next frame of the same
//! track, the Opus packet, or Matroska `DefaultDuration`; audio frames
//! partly outside the append window are dropped whole; an Opus codec delay
//! is not taken off the times (the first few milliseconds play); a
//! `changeType()` to another codec is accepted by the parser but the
//! element keeps decoding with the codec it started with.

use crate::media::{AudioCodec, AudioInfo, Failure, FrameStore, MEDIA_ERR_DECODE, MEDIA_ERR_NETWORK, MEDIA_ERR_SRC_NOT_SUPPORTED, Packet, PacketCodec, VideoCodec};
use std::sync::Arc;

/// SourceBuffers one MediaSource may have; more is a `QuotaExceededError`
/// (`addSourceBuffer()` lets the user agent decide).
const MAX_SOURCE_BUFFERS: usize = 8;

/// Bytes waiting in one SourceBuffer's input buffer, at most; a bigger
/// append is a `QuotaExceededError` (MSE "prepare append": the buffer is full).
pub const MAX_APPEND_BYTES: usize = 64 << 20;

/// `MediaSource.readyState` (MSE `ReadyState` enum).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadyState {
    Closed,
    Open,
    Ended,
}

impl ReadyState {
    pub fn as_str(self) -> &'static str {
        match self {
            ReadyState::Closed => "closed",
            ReadyState::Open => "open",
            ReadyState::Ended => "ended",
        }
    }
}

/// The byte stream format of a SourceBuffer (the MSE Byte Stream Format
/// Registry: "WebM Byte Stream Format" and "ISO BMFF Byte Stream Format").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    WebM,
    Mp4,
}

/// `MediaSource.isTypeSupported()` (MSE `MediaSource` interface): the container of a MIME type
/// whose codecs we all decode. Only what plays is advertised: `video/webm`
/// with VP8, VP9 (profile 0, 8 bit), Opus or Vorbis; `audio/webm` with
/// Opus or Vorbis; `video/mp4` with `vp08`/`vp09` (and Opus); `audio/mp4`
/// with Opus. WebM without a `codecs` parameter is accepted (its codecs are
/// the ones above in practice); MP4 without one is not (it is usually
/// H.264 and AAC).
pub fn type_supported(mime: &str) -> Option<Container> {
    let mut parts = mime.split(';');
    let essence = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    let mut codecs: Option<Vec<String>> = None;
    let (mut width, mut height, mut framerate) = (None, None, None);
    for p in parts {
        let Some((k, v)) = p.split_once('=') else { continue };
        let k = k.trim().to_ascii_lowercase();
        let v = v.trim().trim_matches('"');
        match k.as_str() {
            "codecs" => codecs = Some(v.split(',').map(|c| c.trim().to_ascii_lowercase()).filter(|c| !c.is_empty()).collect()),
            "width" => width = Some(v.parse::<f64>().ok()?),
            "height" => height = Some(v.parse::<f64>().ok()?),
            "framerate" => framerate = Some(v.parse::<f64>().ok()?),
            // Opus and Vorbis as we play them: up to 8 channels.
            "channels" => {
                if !v.parse::<u32>().is_ok_and(|c| (1..=8).contains(&c)) {
                    return None;
                }
            }
            // Only standard-dynamic-range video: no HDR transfer functions.
            "eotf" => {
                if !v.eq_ignore_ascii_case("bt709") {
                    return None;
                }
            }
            _ => {}
        }
    }
    // Video is decoded in software on one thread: say no to sizes and frame
    // rates it cannot keep up with, as browsers answer for what they can
    // play smoothly. Players (YouTube's among them) pick their formats from
    // these answers, and probe with nonsense like `width=99999` to see
    // whether a browser looks at them at all.
    // What is in the way differs by decoder: our own VP8/VP9 decoders run
    // on one thread; H.264 goes to the system's decoder, which is far faster.
    let listed = codecs.as_deref().unwrap_or(&[]);
    let system_video = listed.iter().any(|c| crate::media::h264_codec_string(c)) && !listed.iter().any(|c| c.starts_with("vp"));
    let limit = if system_video {
        if crate::sysdec::is_brokered() { IPC_SYSTEM_VIDEO_LIMIT } else { SYSTEM_VIDEO_LIMIT }
    } else {
        OWN_VIDEO_LIMIT
    };
    if !video_size_supported(width, height, framerate, limit) {
        return None;
    }
    // vp09.PP.LL.DD...: profile 0, 8-bit only ("VP Codec ISO Media File
    // Format Binding", Codecs Parameter String).
    let vp9 = |c: &str| c == "vp9" || c == "vp9.0" || (c.starts_with("vp09.00.") && c.split('.').nth(3).is_none_or(|d| d == "08"));
    let vp8 = |c: &str| c == "vp8" || c == "vp8.0" || c.starts_with("vp08.");
    let (h264, aac) = (crate::media::h264_codec_string, crate::media::aac_codec_string);
    let (container, ok): (Container, &dyn Fn(&str) -> bool) = match essence.as_str() {
        "video/webm" => (Container::WebM, &|c: &str| vp8(c) || vp9(c) || c == "opus" || c == "vorbis"),
        "audio/webm" => (Container::WebM, &|c: &str| c == "opus" || c == "vorbis"),
        "video/mp4" => (Container::Mp4, &|c: &str| vp8(c) || vp9(c) || c == "opus" || h264(c) || aac(c)),
        "audio/mp4" => (Container::Mp4, &|c: &str| c == "opus" || aac(c)),
        _ => return None,
    };
    match codecs {
        None if container == Container::WebM => Some(container),
        None => None,
        Some(c) if !c.is_empty() && c.iter().all(|c| ok(c)) => Some(container),
        Some(_) => None,
    }
}

/// The largest video we offer to play: 854x480 (480p) at up to 30 frames a
/// second, which the VP9 decoder keeps up with in real time on one core
/// (about 15 ms a frame); 720p takes about 35 ms a frame.
const OWN_VIDEO_LIMIT: VideoLimit = VideoLimit { long: 854.0, short: 480.0, framerate: 30.0, pixel_rate: 854.0 * 480.0 * 30.0 };
/// The largest H.264 video we offer to play through the system's decoder:
/// 1920x1080 at up to 60 frames a second. Measured with FFmpeg 6.1 on a
/// 12-thread desktop (2026-12-07), decoding and converting a frame to RGBA
/// takes about 7 ms at 720p and 13 to 15 ms at 1080p, and a window showed
/// 1080p at 50 frames a second without dropping any.
const SYSTEM_VIDEO_LIMIT: VideoLimit = VideoLimit { long: 1920.0, short: 1080.0, framerate: 60.0, pixel_rate: 1920.0 * 1080.0 * 60.0 };
/// The H.264 limit when system decoding runs in `--media-process`: as many
/// pixels a second as 1080p at 30 frames a second, at up to 60 frames a
/// second (so 1080p30, 720p50 and 720p60, but not 1080p50). Each decode call answers with the pictures
/// it produced (one NV12 picture is about 3 MB at 1080p), far below the
/// 64 MiB `MAX_FRAME_BYTES`. Measured on Windows with Media Foundation
/// (2026-12-10): decoding takes 3.9 ms a frame at 1080p, and a 1080p25
/// file played through the media process with no frames dropped. The
/// colour conversion when painting (about 20 ms for a 1080p-sized picture
/// on the CPU path) costs the same whatever the source size, so 60 frames
/// a second is not offered at 1080p.
/// Until 2026-12-13 the limit was a flat 30 frames a second, whatever the
/// size. Broadcasters send 50 frames a second at every size (SVT Play),
/// and a player that hears no to all of them (dash.js removes every
/// representation) plays the sound alone.
const IPC_SYSTEM_VIDEO_LIMIT: VideoLimit = VideoLimit { long: 1920.0, short: 1080.0, framerate: 60.0, pixel_rate: 1920.0 * 1080.0 * 30.0 };

/// The longer and shorter side and the frame rate a decoder keeps up with.
#[derive(Clone, Copy)]
struct VideoLimit {
    long: f64,
    short: f64,
    framerate: f64,
    /// Pixels a second (width × height × frame rate), when both the size
    /// and the frame rate are given.
    pixel_rate: f64,
}

/// Whether `isTypeSupported`'s `width`/`height`/`framerate` parameters
/// (when given) describe a video we can decode smoothly.
fn video_size_supported(width: Option<f64>, height: Option<f64>, framerate: Option<f64>, limit: VideoLimit) -> bool {
    let positive = |v: Option<f64>| v.is_none_or(|v| v.is_finite() && v > 0.0);
    if !positive(width) || !positive(height) || !positive(framerate) {
        return false;
    }
    let (w, h) = (width.unwrap_or(1.0), height.unwrap_or(1.0));
    // Either side alone may be given; a portrait video swaps them.
    let pixels_ok = w * h <= limit.long * limit.short && w.max(h) <= limit.long && w.min(h) <= limit.short;
    let rate_ok = framerate.is_none_or(|f| f <= limit.framerate + 0.5 && (width.is_none() || height.is_none() || w * h * f <= limit.pixel_rate * 1.01));
    pixels_ok && rate_ok
}

/// What a track buffer holds, for the element's decoders.
#[derive(Clone, Debug)]
pub enum TrackInfo {
    Video { codec: VideoCodec, width: u32, height: u32 },
    Audio(AudioInfo),
}

/// A track buffer (MSE "track buffer"): the coded frames of one track
/// of a SourceBuffer and the variables of the coded frame processing.
struct TrackBuffer {
    /// The track's number in the byte stream (Matroska TrackNumber, MP4
    /// `track_ID`).
    number: u64,
    info: TrackInfo,
    /// Seconds per frame when the container says (Matroska DefaultDuration).
    default_duration: Option<f64>,
    /// MP4 media timescale (units per second); 0 for WebM.
    timescale: u32,
    store: Arc<FrameStore>,
    last_decode_timestamp: Option<f64>,
    last_frame_duration: Option<f64>,
    highest_end_timestamp: Option<f64>,
    need_random_access_point: bool,
}

impl TrackBuffer {
    fn is_video(&self) -> bool {
        matches!(self.info, TrackInfo::Video { .. })
    }

    /// The track's ranges (MSE `SourceBuffer.buffered`, "track ranges").
    fn ranges(&self) -> Vec<(f64, f64)> {
        self.store.ranges()
    }
}

enum Parser {
    WebM(Box<slop_media::webm::Demuxer>),
    Mp4(Box<slop_media::mp4::Demuxer>),
}

impl Parser {
    fn new(container: Container) -> Parser {
        match container {
            Container::WebM => Parser::WebM(Box::default()),
            Container::Mp4 => Parser::Mp4(Box::default()),
        }
    }
}

/// One coded frame as it leaves the demuxer, times in seconds.
struct CodedFrame {
    track: u64,
    pts: f64,
    dts: f64,
    duration: Option<f64>,
    keyframe: bool,
    discard: f64,
    data: Vec<u8>,
}

/// What an append did that the MediaSource or the page must know.
#[derive(Debug, Default, Clone, Copy)]
pub struct Appended {
    /// The first initialization segment arrived: the SourceBuffer is now
    /// active (MSE "initialization segment received": `addsourcebuffer` on
    /// `activeSourceBuffers`).
    pub first_init: bool,
}

/// The native state of one `SourceBuffer` (MSE `SourceBuffer` interface).
pub struct SourceBuffer {
    pub id: u32,
    parser: Parser,
    /// `mode == "sequence"`.
    sequence: bool,
    pub timestamp_offset: f64,
    append_window: (f64, f64),
    group_start_timestamp: Option<f64>,
    group_end_timestamp: f64,
    first_init_received: bool,
    /// The tracks of the last initialization segment (with codec config bytes),
    /// to notice a new one even when dimensions stay unchanged.
    init_signature: Vec<(u64, String, Vec<u8>)>,
    /// The tracks of the first one may change codec after `changeType()`.
    pending_change_type: bool,
    tracks: Vec<TrackBuffer>,
    /// The input buffer: bytes appended, not yet parsed.
    input: Vec<u8>,
}

impl SourceBuffer {
    fn new(id: u32, container: Container) -> SourceBuffer {
        SourceBuffer {
            id,
            parser: Parser::new(container),
            sequence: false,
            timestamp_offset: 0.0,
            append_window: (0.0, f64::INFINITY),
            group_start_timestamp: None,
            group_end_timestamp: 0.0,
            first_init_received: false,
            init_signature: Vec::new(),
            pending_change_type: false,
            tracks: Vec::new(),
            input: Vec::new(),
        }
    }

    /// Setting `mode` (MSE `SourceBuffer.mode`): `sequence` starts a new coded frame group
    /// at the group end timestamp.
    pub fn set_sequence(&mut self, sequence: bool) {
        if sequence {
            self.group_start_timestamp = Some(self.group_end_timestamp);
        }
        self.sequence = sequence;
    }

    /// Setting `timestampOffset` (MSE `SourceBuffer.timestampOffset`): in `sequence` mode the next
    /// coded frame group starts there.
    pub fn set_timestamp_offset(&mut self, offset: f64) {
        self.timestamp_offset = offset;
        if self.sequence {
            self.group_start_timestamp = Some(offset);
        }
    }

    /// `appendWindowStart` and `appendWindowEnd` (checked by the caller).
    pub fn set_append_window(&mut self, start: f64, end: f64) {
        self.append_window = (start, end);
    }

    /// MSE "reset parser state": drop what is half parsed and start
    /// a new coded frame group.
    fn reset_parser_state(&mut self) {
        match &mut self.parser {
            Parser::WebM(d) => d.reset_parser(),
            Parser::Mp4(d) => d.reset_parser(),
        }
        for t in &mut self.tracks {
            t.last_decode_timestamp = None;
            t.last_frame_duration = None;
            t.highest_end_timestamp = None;
            t.need_random_access_point = true;
        }
        if self.sequence {
            self.group_start_timestamp = Some(self.group_end_timestamp);
        }
        self.input.clear();
    }

    /// `abort()` (MSE `SourceBuffer.abort()`): reset the parser and the append window.
    pub fn abort(&mut self) {
        self.reset_parser_state();
        self.append_window = (0.0, f64::INFINITY);
    }

    /// `changeType()` (MSE `SourceBuffer.changeType()`): parse a new byte stream format from now on;
    /// the next initialization segment may change the codecs.
    pub fn change_type(&mut self, container: Container) {
        self.reset_parser_state();
        self.parser = Parser::new(container);
        self.init_signature.clear();
        self.pending_change_type = true;
    }

    /// Bytes waiting to be parsed: an append is "added to the end of the
    /// input buffer" when `appendBuffer()` is called (MSE "prepare append" and `appendBuffer()`).
    pub fn queue(&mut self, bytes: Vec<u8>) -> Result<(), &'static str> {
        if self.input.len() + bytes.len() > MAX_APPEND_BYTES {
            return Err("QuotaExceededError");
        }
        self.input.extend_from_slice(&bytes);
        Ok(())
    }

    /// The tracks of the init segment the parser has, once it has one.
    fn signature(&self) -> Option<Vec<(u64, String, Vec<u8>)>> {
        match &self.parser {
            Parser::WebM(d) if d.is_initialized() => Some(
                d.tracks()
                    .iter()
                    .map(|t| {
                        let size = t.video.as_ref().map_or((0, 0), |v| (v.pixel_width, v.pixel_height));
                        (t.number, format!("{} {:?}", t.codec_id, size), t.codec_private.clone())
                    })
                    .collect(),
            ),
            Parser::Mp4(d) if d.has_init() => Some(
                d.tracks()
                    .iter()
                    .map(|t| {
                        let cfg = t.config().map_or_else(Vec::new, |c| c.data.clone());
                        (u64::from(t.id), format!("{:?} {} {} {}", t.entry().map(|e| e.fourcc), t.width, t.height, t.timescale), cfg)
                    })
                    .collect(),
            ),
            _ => None,
        }
    }

    /// The audio and video tracks of the parser's init segment, or why one
    /// cannot be played (MSE "initialization segment received": unsupported codecs are an
    /// append error).
    fn init_tracks(&self) -> Result<Vec<(u64, TrackInfo, Option<f64>, u32)>, String> {
        let mut out = Vec::new();
        match &self.parser {
            Parser::WebM(d) => {
                use slop_media::webm::TrackKind;
                for t in d.tracks() {
                    let info = match t.kind {
                        TrackKind::Video => {
                            let codec = match t.codec_id.as_str() {
                                "V_VP8" if !t.content_encoded => VideoCodec::Vp8,
                                "V_VP9" if !t.content_encoded => VideoCodec::Vp9,
                                other => return Err(format!("video codec not supported: {other}")),
                            };
                            let (width, height) = t.video.as_ref().map_or((0, 0), |v| (v.pixel_width.min(u64::from(u32::MAX)) as u32, v.pixel_height.min(u64::from(u32::MAX)) as u32));
                            TrackInfo::Video { codec, width, height }
                        }
                        TrackKind::Audio => match crate::media::audio_info_webm(t) {
                            Some((info, _delay)) => TrackInfo::Audio(info),
                            None => return Err(format!("audio codec not supported: {}", t.codec_id)),
                        },
                        _ => continue,
                    };
                    out.push((t.number, info, t.default_duration_ns.map(|d| d as f64 / 1e9), 0));
                }
            }
            Parser::Mp4(d) => {
                use slop_media::mp4::{Codec, TrackKind};
                for t in d.tracks() {
                    let info = match (t.kind, t.codec()) {
                        (TrackKind::Video, Codec::Vp8 | Codec::Vp9) => {
                            let codec = if t.codec() == Codec::Vp8 { VideoCodec::Vp8 } else { VideoCodec::Vp9 };
                            let (width, height) = t.entry().and_then(|e| e.video).map_or((t.width, t.height), |v| (u32::from(v.width), u32::from(v.height)));
                            TrackInfo::Video { codec, width, height }
                        }
                        (TrackKind::Audio, Codec::Opus) => {
                            let head = t.config().and_then(|c| crate::media::opus_head_from_dops(&c.data)).filter(|h| h.mapping_family == 0);
                            let Some(head) = head else { return Err("Opus track without a usable dOps box".into()) };
                            let channels = u16::from(head.channels);
                            TrackInfo::Audio(AudioInfo { codec: crate::media::AudioCodec::Opus(head), rate: 48_000, channels, pre_roll: 0.08 })
                        }
                        // H.264 and AAC where the system decodes them.
                        (TrackKind::Video, Codec::Avc) if crate::sysdec::supports(slop_media::codec::ExternalCodec::H264) => {
                            let Some(config) = t.config() else { return Err("H.264 track without an avcC box".into()) };
                            let (width, height) = t.entry().and_then(|e| e.video).map_or((t.width, t.height), |v| (u32::from(v.width), u32::from(v.height)));
                            TrackInfo::Video { codec: VideoCodec::H264(Arc::new(config.data.clone())), width, height }
                        }
                        (TrackKind::Audio, Codec::Mp4a) if crate::sysdec::supports(slop_media::codec::ExternalCodec::Aac) => {
                            let Some((info, _)) = t.config().and_then(|c| crate::media::aac_info(&c.data)) else { return Err("AAC track without a usable esds box".into()) };
                            TrackInfo::Audio(info)
                        }
                        (TrackKind::Video | TrackKind::Audio, c) => return Err(format!("codec not supported: {c:?}")),
                        _ => continue,
                    };
                    let rate = t.timescale;
                    let default = (t.defaults.duration > 0 && rate > 0).then(|| f64::from(t.defaults.duration) / f64::from(rate));
                    out.push((u64::from(t.id), info, default, rate));
                }
            }
        }
        if out.is_empty() {
            return Err("initialization segment without audio or video tracks".into());
        }
        Ok(out)
    }

    /// The duration an initialization segment gives, or +Infinity.
    fn init_duration(&self) -> f64 {
        let d = match &self.parser {
            Parser::WebM(d) => d.info().duration_ns.map(|ns| ns / 1e9),
            Parser::Mp4(d) => d
                .movie()
                .filter(|m| m.timescale > 0)
                .and_then(|m| {
                    let units = m.fragment_duration.unwrap_or(m.duration);
                    (units > 0 && units != u64::MAX && units != u64::from(u32::MAX)).then(|| units as f64 / f64::from(m.timescale))
                }),
        };
        d.filter(|d| d.is_finite() && *d > 0.0).unwrap_or(f64::INFINITY)
    }

    /// MSE "initialization segment received": set up the track
    /// buffers from the first one; later ones must have the same tracks.
    fn init_segment_received(&mut self) -> Result<bool, String> {
        let tracks = self.init_tracks()?;
        if !self.first_init_received {
            self.tracks = tracks
                .into_iter()
                .map(|(number, info, default_duration, timescale)| TrackBuffer {
                    number,
                    info,
                    default_duration,
                    timescale,
                    store: FrameStore::new(),
                    last_decode_timestamp: None,
                    last_frame_duration: None,
                    highest_end_timestamp: None,
                    need_random_access_point: true,
                })
                .collect();
            self.first_init_received = true;
            return Ok(true);
        }
        // Step 3.1: as many audio and video tracks as the first one had,
        // matched in order of kind.
        let kinds = |v: &mut dyn Iterator<Item = bool>| v.fold((0, 0), |(a, b), video| if video { (a, b + 1) } else { (a + 1, b) });
        let old = kinds(&mut self.tracks.iter().map(TrackBuffer::is_video));
        let new = kinds(&mut tracks.iter().map(|t| matches!(t.1, TrackInfo::Video { .. })));
        if old != new {
            return Err("initialization segment with different tracks".into());
        }
        // Each new track goes to the buffer of its kind with its number, or
        // else to the first buffer of its kind not matched yet.
        let mut matched = vec![false; self.tracks.len()];
        for (number, info, default_duration, timescale) in tracks {
            let video = matches!(info, TrackInfo::Video { .. });
            let same = |t: &TrackBuffer| t.is_video() == video;
            let at = self.tracks.iter().enumerate().position(|(i, t)| !matched[i] && same(t) && t.number == number);
            let at = at.or_else(|| self.tracks.iter().enumerate().position(|(i, t)| !matched[i] && same(t)));
            if let Some(i) = at {
                matched[i] = true;
                let t = &mut self.tracks[i];
                t.number = number;
                t.info = info;
                t.default_duration = default_duration;
                t.timescale = timescale;
            }
        }
        for t in &mut self.tracks {
            t.need_random_access_point = true;
        }
        self.pending_change_type = false;
        Ok(false)
    }

    /// The coded frames the parser has ready.
    fn take_frames(&mut self) -> Vec<CodedFrame> {
        match &mut self.parser {
            Parser::WebM(d) => d
                .take_frames()
                .into_iter()
                .map(|f| {
                    let t = f.timestamp_ns as f64 / 1e9;
                    let audio = self.tracks.iter().any(|tb| tb.number == f.track && !tb.is_video());
                    CodedFrame {
                        track: f.track,
                        pts: t,
                        dts: t,
                        duration: f.duration_ns.filter(|&d| d > 0).map(|d| d as f64 / 1e9),
                        // Every Opus and Vorbis packet is a random access point.
                        keyframe: f.keyframe || audio,
                        discard: f.discard_padding_ns.unwrap_or(0).max(0) as f64 / 1e9,
                        data: f.data,
                    }
                })
                .collect(),
            Parser::Mp4(d) => d
                .take_samples()
                .into_iter()
                .map(|s| {
                    let tb = self.tracks.iter().find(|t| t.number == u64::from(s.track_id));
                    let scale = f64::from(tb.map_or(0, |t| t.timescale).max(1));
                    let audio = tb.is_some_and(|t| !t.is_video());
                    CodedFrame {
                        track: u64::from(s.track_id),
                        pts: s.pts as f64 / scale,
                        dts: s.dts as f64 / scale,
                        duration: (s.duration > 0).then(|| f64::from(s.duration) / scale),
                        keyframe: s.keyframe || audio,
                        discard: 0.0,
                        data: s.data,
                    }
                })
                .collect(),
        }
    }

    /// Fill in the durations the container left out: the gap to the next
    /// frame of the same track, an Opus packet's length, the track's
    /// default, or the last duration seen.
    fn estimate_durations(&self, frames: &mut [CodedFrame]) {
        for i in 0..frames.len() {
            if frames[i].duration.is_some() {
                continue;
            }
            let track = frames[i].track;
            let Some(tb) = self.tracks.iter().find(|t| t.number == track) else { continue };
            let opus = matches!(&tb.info, TrackInfo::Audio(AudioInfo { codec: crate::media::AudioCodec::Opus(_), .. }));
            let estimate = if opus {
                slop_media::opus::packet_samples(&frames[i].data).ok().filter(|&n| n > 0).map(|n| n as f64 / 48_000.0)
            } else {
                None
            }
            .or_else(|| frames[i + 1..].iter().find(|f| f.track == track).map(|f| f.pts - frames[i].pts).filter(|d| *d > 0.0))
            .or(tb.default_duration)
            .or(tb.last_frame_duration)
            .unwrap_or(if tb.is_video() { 1.0 / 30.0 } else { 0.02 });
            frames[i].duration = Some(estimate);
        }
    }

    /// The segment parser loop for what is in the input buffer (MSE "segment parser loop"),
    /// then the coded frame processing of every frame it gave. Returns
    /// whether this was the first initialization segment, the duration it
    /// gives, and the group end timestamp afterwards.
    fn append(&mut self) -> Result<(Appended, Option<f64>), String> {
        let input = std::mem::take(&mut self.input);
        match &mut self.parser {
            Parser::WebM(d) => d.push(&input).map_err(|e| format!("webm: {e}"))?,
            Parser::Mp4(d) => d.push(&input).map_err(|e| format!("mp4: {e}"))?,
        }
        let mut appended = Appended::default();
        let mut init_duration = None;
        if let Some(signature) = self.signature()
            && signature != self.init_signature
        {
            appended.first_init = self.init_segment_received()?;
            if appended.first_init {
                init_duration = Some(self.init_duration());
            }
            self.init_signature = signature;
        }
        let mut frames = self.take_frames();
        if !frames.is_empty() && !self.first_init_received {
            return Err("media segment before the first initialization segment".into());
        }
        self.estimate_durations(&mut frames);
        for frame in frames {
            self.process(frame);
        }
        if let Parser::WebM(d) = &mut self.parser {
            d.forget_segment_size();
        }
        Ok((appended, init_duration))
    }

    /// MSE "coded frame processing" for one frame.
    fn process(&mut self, frame: CodedFrame) {
        let Some(index) = self.tracks.iter().position(|t| t.number == frame.track) else {
            return; // A track we do not play (subtitles, ...).
        };
        let duration = frame.duration.unwrap_or(0.0).max(0.0);
        // Step 1 is a loop: a discontinuity (step 6) starts it again.
        for _attempt in 0..2 {
            let (mut pts, mut dts) = (frame.pts, frame.dts);
            // Step 1.2: in sequence mode a new coded frame group starts at
            // the group start timestamp.
            if self.sequence
                && let Some(start) = self.group_start_timestamp.take()
            {
                self.timestamp_offset = start - pts;
                self.group_end_timestamp = start;
                for t in &mut self.tracks {
                    t.need_random_access_point = true;
                }
            }
            // Step 1.3: timestampOffset.
            if self.timestamp_offset != 0.0 {
                pts += self.timestamp_offset;
                dts += self.timestamp_offset;
            }
            let t = &self.tracks[index];
            // Step 1.6: a decode timestamp going back, or jumping ahead by
            // more than twice the last frame duration, is a discontinuity.
            if let (Some(last), Some(last_duration)) = (t.last_decode_timestamp, t.last_frame_duration)
                && (dts < last || dts - last > 2.0 * last_duration)
            {
                if self.sequence {
                    self.group_start_timestamp = Some(self.group_end_timestamp);
                } else {
                    self.group_end_timestamp = pts;
                }
                for t in &mut self.tracks {
                    t.last_decode_timestamp = None;
                    t.last_frame_duration = None;
                    t.highest_end_timestamp = None;
                    t.need_random_access_point = true;
                }
                continue;
            }
            self.add_frame(index, &frame, pts, dts, duration);
            return;
        }
    }

    /// Steps 1.7 to 1.19 of the coded frame processing: the append window,
    /// random access points, overlaps, then the frame goes in.
    fn add_frame(&mut self, index: usize, frame: &CodedFrame, pts: f64, dts: f64, duration: f64) {
        let frame_end = pts + duration;
        let (window_start, window_end) = self.append_window;
        let t = &mut self.tracks[index];
        // Steps 1.8-1.9: outside the append window.
        if pts < window_start || frame_end > window_end {
            t.need_random_access_point = true;
            return;
        }
        // Step 1.10: after a discontinuity, start again at a key frame.
        if t.need_random_access_point {
            if !frame.keyframe {
                return;
            }
            t.need_random_access_point = false;
        }
        let video = t.is_video();
        // Step 1.13: a frame starting inside an existing one, at the start
        // of a coded frame group. Video: the existing one goes when they
        // start within a microsecond; audio: it goes (no splicing).
        if t.last_decode_timestamp.is_none()
            && let Some((start, _end, _key)) = t.store.covering(pts)
            && (!video || pts - start < 1e-6)
        {
            t.store.remove(start, start + 1e-9, video);
        }
        // Steps 1.14-1.15: frames this one overlaps go, with the frames
        // that depend on them up to the next key frame.
        match t.highest_end_timestamp {
            None => {
                t.store.remove(pts, frame_end.max(pts + 1e-9), video);
            }
            Some(highest) if highest <= pts => {
                t.store.remove(highest, frame_end.max(highest + 1e-9), video);
            }
            Some(_) => {}
        }
        // Step 1.16: into the track buffer, tagged with the active init
        // segment's codec config so ABR/changeType switches happen at the
        // exact packet boundary instead of corrupting earlier buffered frames.
        let codec = match &t.info {
            TrackInfo::Video { codec, .. } => Some(PacketCodec::Video(codec.clone())),
            TrackInfo::Audio(AudioInfo { codec: AudioCodec::Aac(cfg), .. }) => Some(PacketCodec::Aac(cfg.clone())),
            TrackInfo::Audio(_) => None,
        };
        let packet = Packet { dts: Some(dts), pts, keyframe: frame.keyframe, discard: frame.discard, data: frame.data.clone(), codec };
        t.store.insert(packet, frame_end);
        // Steps 1.17-1.19.
        t.last_decode_timestamp = Some(dts);
        t.last_frame_duration = Some(duration);
        t.highest_end_timestamp = Some(t.highest_end_timestamp.map_or(frame_end, |h| h.max(frame_end)));
        if frame_end > self.group_end_timestamp {
            self.group_end_timestamp = frame_end;
        }
    }

    /// The SourceBuffer's ranges (MSE `SourceBuffer.buffered`): the intersection of
    /// its track ranges, the last range of each reaching `highest_end` when
    /// the MediaSource has ended.
    fn buffered(&self, ended_at: Option<f64>) -> Vec<(f64, f64)> {
        let mut out: Option<Vec<(f64, f64)>> = None;
        for t in &self.tracks {
            let mut ranges = t.ranges();
            if let (Some(end), Some(last)) = (ended_at, ranges.last_mut()) {
                last.1 = last.1.max(end);
            }
            out = Some(match out {
                None => ranges,
                Some(prev) => intersect(&prev, &ranges),
            });
        }
        out.unwrap_or_default()
    }

    /// MSE "coded frame removal" of `start..end` from every track.
    fn remove(&mut self, start: f64, end: f64) {
        for t in &mut self.tracks {
            t.store.remove(start, end, t.is_video());
        }
    }

    fn highest_end(&self) -> Option<f64> {
        self.tracks.iter().filter_map(|t| t.store.highest_end()).reduce(f64::max)
    }
}

/// The intersection of two sorted lists of disjoint ranges.
pub fn intersect(a: &[(f64, f64)], b: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < a.len() && j < b.len() {
        let (s, e) = (a[i].0.max(b[j].0), a[i].1.min(b[j].1));
        if s < e {
            out.push((s, e));
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

/// Why `endOfStream()` was called with an error (MSE `EndOfStreamError` enum).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndError {
    Network,
    Decode,
}

impl EndError {
    /// The `MediaError` the element gets (MSE "end of stream
    /// algorithm"): before any metadata it is the "dedicated media
    /// source failure steps" (unsupported source).
    pub fn failure(self, have_metadata: bool) -> Failure {
        match (self, have_metadata) {
            (_, false) => (MEDIA_ERR_SRC_NOT_SUPPORTED, "the media source failed before its metadata".into()),
            (EndError::Network, true) => (MEDIA_ERR_NETWORK, "the media source ended with a network error".into()),
            (EndError::Decode, true) => (MEDIA_ERR_DECODE, "the media source ended with a decode error".into()),
        }
    }
}

/// The native state of one `MediaSource` (MSE `MediaSource` interface).
pub struct MediaSource {
    ready_state: ReadyState,
    duration: f64,
    buffers: Vec<SourceBuffer>,
    /// `setLiveSeekableRange()`.
    live_seekable: Option<(f64, f64)>,
    /// Events to fire at the MediaSource, in order.
    pub events: Vec<&'static str>,
    /// An `endOfStream(error)` the element has not seen yet.
    failure: Option<EndError>,
}

impl Default for MediaSource {
    fn default() -> Self {
        MediaSource { ready_state: ReadyState::Closed, duration: f64::NAN, buffers: Vec::new(), live_seekable: None, events: Vec::new(), failure: None }
    }
}

impl MediaSource {
    pub fn ready_state(&self) -> ReadyState {
        self.ready_state
    }

    /// `duration`: NaN while closed.
    pub fn duration(&self) -> f64 {
        if self.ready_state == ReadyState::Closed { f64::NAN } else { self.duration }
    }

    fn buffer_mut(&mut self, id: u32) -> Option<&mut SourceBuffer> {
        self.buffers.iter_mut().find(|b| b.id == id)
    }

    fn buffer(&self, id: u32) -> Option<&SourceBuffer> {
        self.buffers.iter().find(|b| b.id == id)
    }

    /// Run `f` on SourceBuffer `id`, if it is still in `sourceBuffers`.
    pub fn with_buffer<T>(&mut self, id: u32, f: impl FnOnce(&mut SourceBuffer) -> T) -> Option<T> {
        self.buffer_mut(id).map(f)
    }

    /// `addSourceBuffer()`, after the type and state checks:
    /// `Err` names the exception (`QuotaExceededError`).
    pub fn add_source_buffer(&mut self, id: u32, container: Container) -> Result<(), &'static str> {
        if self.buffers.len() >= MAX_SOURCE_BUFFERS {
            return Err("QuotaExceededError");
        }
        self.buffers.push(SourceBuffer::new(id, container));
        Ok(())
    }

    /// `removeSourceBuffer()`.
    pub fn remove_source_buffer(&mut self, id: u32) {
        self.buffers.retain(|b| b.id != id);
    }

    /// The ids of the SourceBuffers, in order.
    #[cfg(test)]
    pub fn buffer_ids(&self) -> Vec<u32> {
        self.buffers.iter().map(|b| b.id).collect()
    }

    /// `appendBuffer()` while `readyState` is `ended` sets it back to
    /// `open` (MSE "prepare append"), as do `remove()` and
    /// the attribute setters.
    pub fn reopen(&mut self) {
        if self.ready_state == ReadyState::Ended {
            self.ready_state = ReadyState::Open;
            self.events.push("sourceopen");
            for b in &self.buffers {
                for t in &b.tracks {
                    t.store.set_ended(false);
                }
            }
        }
    }

    /// The buffer append algorithm (MSE "buffer append") for what SourceBuffer `id`
    /// has queued. On error the parser state is reset; the caller runs the
    /// "append error algorithm" (events, then `endOfStream("decode")`).
    pub fn append(&mut self, id: u32) -> Result<Appended, String> {
        let Some(buffer) = self.buffer_mut(id) else { return Err("the SourceBuffer was removed".into()) };
        match buffer.append() {
            Ok((appended, init_duration)) => {
                let group_end = buffer.group_end_timestamp;
                // "Initialization segment received": the first init segment sets an unknown duration.
                if let Some(d) = init_duration
                    && self.duration.is_nan()
                {
                    self.duration_change(d);
                }
                // "Coded frame processing": frames past the duration extend it.
                if group_end.is_finite() && (self.duration.is_nan() || group_end > self.duration) {
                    self.duration_change(if self.duration.is_nan() { group_end } else { group_end.max(self.duration) });
                }
                Ok(appended)
            }
            Err(e) => {
                buffer.reset_parser_state();
                Err(e)
            }
        }
    }

    /// `remove()`'s range removal (MSE "range removal") on SourceBuffer `id`.
    pub fn remove(&mut self, id: u32, start: f64, end: f64) {
        if let Some(b) = self.buffer_mut(id) {
            b.remove(start, end);
        }
    }

    /// The highest end time of any track buffer (MSE "end of stream algorithm").
    fn highest_end(&self) -> f64 {
        self.buffers.iter().filter_map(SourceBuffer::highest_end).fold(0.0, f64::max)
    }

    /// The "duration change" algorithm (MSE): never below what is
    /// buffered.
    fn duration_change(&mut self, new: f64) {
        if new == self.duration {
            return;
        }
        self.duration = new.max(self.highest_end());
    }

    /// Setting `duration`, after the state checks: `Err` names
    /// the exception when frames are buffered past the new duration.
    pub fn set_duration(&mut self, new: f64) -> Result<(), &'static str> {
        let highest_pts = self.buffers.iter().flat_map(|b| b.tracks.iter().filter_map(|t| t.store.highest_pts())).fold(f64::NEG_INFINITY, f64::max);
        if new < highest_pts {
            return Err("InvalidStateError");
        }
        self.duration_change(new);
        Ok(())
    }

    /// `endOfStream()` (MSE "end of stream algorithm"),
    /// after the state checks.
    pub fn end_of_stream(&mut self, error: Option<EndError>) {
        if self.ready_state == ReadyState::Closed {
            return;
        }
        if error.is_none() {
            let highest = self.highest_end();
            self.duration_change(highest);
        }
        self.failure = error;
        self.ready_state = ReadyState::Ended;
        self.events.push("sourceended");
        for b in &self.buffers {
            for t in &b.tracks {
                t.store.set_ended(true);
            }
        }
    }

    /// `setLiveSeekableRange()` / `clearLiveSeekableRange()`.
    pub fn set_live_seekable(&mut self, range: Option<(f64, f64)>) {
        self.live_seekable = range;
    }

    /// The error of an `endOfStream(error)`, once.
    pub fn take_failure(&mut self) -> Option<EndError> {
        self.failure.take()
    }

    /// Attaching to a media element (MSE "attaching to a media element"): only a closed MediaSource
    /// can be; it opens.
    pub fn attach(&mut self) -> bool {
        if self.ready_state != ReadyState::Closed {
            return false;
        }
        self.ready_state = ReadyState::Open;
        self.events.push("sourceopen");
        true
    }

    /// Detaching from the media element (MSE "detaching from a media element"): closed, no duration,
    /// no SourceBuffers.
    pub fn detach(&mut self) {
        if self.ready_state == ReadyState::Closed {
            return;
        }
        self.ready_state = ReadyState::Closed;
        self.duration = f64::NAN;
        self.buffers.clear();
        self.live_seekable = None;
        self.events.push("sourceclose");
    }

    /// Every SourceBuffer has had its first initialization segment, so the
    /// element can have metadata (MSE "initialization segment received").
    pub fn initialized(&self) -> bool {
        !self.buffers.is_empty() && self.buffers.iter().all(|b| b.first_init_received)
    }

    /// The SourceBuffer's `buffered` ranges.
    pub fn buffered_of(&self, id: u32) -> Vec<(f64, f64)> {
        let ended = (self.ready_state == ReadyState::Ended).then(|| self.highest_end());
        self.buffer(id).map_or_else(Vec::new, |b| b.buffered(ended))
    }

    /// The media element's `buffered` (MSE "HTMLMediaElement
    /// extensions"): the intersection of the active SourceBuffers' ranges.
    pub fn buffered(&self) -> Vec<(f64, f64)> {
        let active: Vec<&SourceBuffer> = self.buffers.iter().filter(|b| b.first_init_received).collect();
        if active.is_empty() {
            return Vec::new();
        }
        let highest = self.highest_end();
        let ended = (self.ready_state == ReadyState::Ended).then_some(highest);
        let mut out = vec![(0.0, highest)];
        for b in active {
            let mut ranges = b.buffered(ended);
            if let (Some(end), Some(last)) = (ended, ranges.last_mut()) {
                last.1 = last.1.max(end);
            }
            out = intersect(&out, &ranges);
        }
        out
    }

    /// The media element's `seekable` (MSE "HTMLMediaElement extensions").
    pub fn seekable(&self) -> Vec<(f64, f64)> {
        let duration = self.duration();
        if duration.is_nan() {
            return Vec::new();
        }
        if duration.is_finite() {
            return vec![(0.0, duration)];
        }
        let buffered = self.buffered();
        match self.live_seekable {
            Some((s, e)) => {
                let start = buffered.first().map_or(s, |b| b.0.min(s));
                let end = buffered.last().map_or(e, |b| b.1.max(e));
                vec![(start, end)]
            }
            None => buffered.last().map_or_else(Vec::new, |b| vec![(0.0, b.1)]),
        }
    }

    /// The first video track of the SourceBuffers, for the element.
    pub fn video_track(&self) -> Option<(VideoCodec, (u32, u32), Arc<FrameStore>)> {
        self.buffers.iter().flat_map(|b| &b.tracks).find_map(|t| match t.info {
            TrackInfo::Video { ref codec, width, height } => Some((codec.clone(), (width, height), t.store.clone())),
            TrackInfo::Audio(_) => None,
        })
    }

    /// The first audio track of the SourceBuffers, for the element.
    pub fn audio_track(&self) -> Option<(AudioInfo, Arc<FrameStore>)> {
        self.buffers.iter().flat_map(|b| &b.tracks).find_map(|t| match &t.info {
            TrackInfo::Audio(info) => Some((info.clone(), t.store.clone())),
            TrackInfo::Video { .. } => None,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// `clip-vp8-opus.webm`: 2 s of 64x48 VP8 at 10 fps (key frames at 0
    /// and 1 s) and 1 s of stereo Opus, in two Clusters.
    pub const CLIP_OPUS: &[u8] = include_bytes!("../testdata/clip-vp8-opus.webm");
    /// `clip-vp8.webm`'s video as VP9 with 2 s of a 550 Hz sine as mono Opus,
    /// as fragmented MP4 (`-c:v libvpx-vp9 -g 10 -c:a libopus -movflags
    /// frag_keyframe+empty_moov+default_base_moof`): `ftyp`, `moov`, then a
    /// `moof`+`mdat` per key frame (0 and 1 s).
    pub const FRAG_MP4: &[u8] = include_bytes!("../testdata/clip-vp9-opus-frag.mp4");

    /// Split a WebM file into its initialization segment (everything
    /// before the first Cluster) and its Clusters, as a DASH packager would.
    pub fn split_webm(file: &[u8]) -> (Vec<u8>, Vec<Vec<u8>>) {
        // An EBML variable-size integer: (value, length).
        fn vint(b: &[u8]) -> (u64, usize) {
            let len = b[0].leading_zeros() as usize + 1;
            let mut v = u64::from(b[0]) & (0xFF >> len);
            for &x in &b[1..len] {
                v = v << 8 | u64::from(x);
            }
            (v, len)
        }
        let id_len = |b: u8| b.leading_zeros() as usize + 1;
        // Skip the EBML header element, then enter the Segment.
        let (size, n) = vint(&file[4..]);
        let mut at = 4 + n + size as usize;
        at += id_len(file[at]);
        at += vint(&file[at..]).1;
        let mut init_end = None;
        let mut clusters = Vec::new();
        while at < file.len() {
            let il = id_len(file[at]);
            let id = &file[at..at + il];
            let (size, n) = vint(&file[at + il..]);
            let end = at + il + n + size as usize;
            if id == [0x1F, 0x43, 0xB6, 0x75] {
                init_end.get_or_insert(at);
                clusters.push(file[at..end].to_vec());
            }
            at = end;
        }
        (file[..init_end.expect("a Cluster")].to_vec(), clusters)
    }

    /// Split a fragmented MP4 into the init segment and `moof`+`mdat` pairs.
    pub fn split_mp4(file: &[u8]) -> (Vec<u8>, Vec<Vec<u8>>) {
        let mut boxes = Vec::new();
        let mut at = 0;
        while at + 8 <= file.len() {
            let size = u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) as usize;
            boxes.push((file[at + 4..at + 8].to_vec(), at, at + size));
            at += size;
        }
        let first_moof = boxes.iter().find(|b| b.0 == b"moof").unwrap().1;
        let mut segments = Vec::new();
        for (i, b) in boxes.iter().enumerate() {
            if b.0 == b"moof" {
                segments.push(file[b.1..boxes[i + 1].2].to_vec());
            }
        }
        (file[..first_moof].to_vec(), segments)
    }

    fn source(container: Container) -> MediaSource {
        let mut ms = MediaSource::default();
        assert!(ms.attach());
        ms.add_source_buffer(1, container).unwrap();
        ms
    }

    fn append(ms: &mut MediaSource, bytes: &[u8]) -> Result<Appended, String> {
        ms.with_buffer(1, |b| b.queue(bytes.to_vec())).unwrap().unwrap();
        ms.append(1)
    }

    fn round(ranges: &[(f64, f64)]) -> Vec<(f64, f64)> {
        ranges.iter().map(|&(s, e)| ((s * 1000.0).round() / 1000.0, (e * 1000.0).round() / 1000.0)).collect()
    }

    #[test]
    fn brokered_h264_limit_is_a_pixel_rate() {
        // SVT Play's ladder: 50 frames a second at every size. Through the
        // media process, 1080p50 is too many pixels a second; 720p50 and
        // below are offered, and so is 1080p at 30.
        let ok = |w: f64, h: f64, f: f64| video_size_supported(Some(w), Some(h), Some(f), IPC_SYSTEM_VIDEO_LIMIT);
        assert!(!ok(1920.0, 1080.0, 50.0));
        assert!(ok(1920.0, 1080.0, 30.0));
        assert!(ok(1920.0, 1080.0, 29.97));
        assert!(ok(1280.0, 720.0, 50.0));
        assert!(ok(1280.0, 720.0, 60.0));
        assert!(ok(640.0, 360.0, 50.0));
        assert!(!ok(640.0, 360.0, 120.0));
        // A frame rate alone, or a size alone, is judged on its own.
        assert!(video_size_supported(None, None, Some(50.0), IPC_SYSTEM_VIDEO_LIMIT));
        assert!(video_size_supported(Some(1920.0), Some(1080.0), None, IPC_SYSTEM_VIDEO_LIMIT));
        // In process, 1080p60 stays offered.
        assert!(video_size_supported(Some(1920.0), Some(1080.0), Some(60.0), SYSTEM_VIDEO_LIMIT));
    }

    #[test]
    fn types_advertise_only_what_we_decode() {
        assert_eq!(type_supported("video/webm"), Some(Container::WebM));
        assert_eq!(type_supported("video/webm; codecs=\"vp9\""), Some(Container::WebM));
        // Sizes and frame rates beyond what software decoding keeps up with
        // are refused, and so are nonsense values.
        assert_eq!(type_supported("video/webm; codecs=\"vp09.00.51.08.01.01.01.01.00\"; width=1920"), None);
        assert_eq!(type_supported("video/webm; codecs=\"vp9\"; width=854; height=480; framerate=30"), Some(Container::WebM));
        assert_eq!(type_supported("video/webm; codecs=\"vp9\"; width=640; height=360; framerate=25"), Some(Container::WebM));
        assert_eq!(type_supported("video/webm; codecs=\"vp9\"; width=1280; height=720"), None);
        assert_eq!(type_supported("video/webm; codecs=\"vp9\"; width=640; height=360; framerate=60"), None);
        assert_eq!(type_supported("video/webm; codecs=\"vp9\"; width=99999; height=99999"), None);
        assert_eq!(type_supported("video/webm; codecs=\"vp9\"; width=abc"), None);
        assert_eq!(type_supported("video/webm; codecs=\"vp9\"; height=480"), Some(Container::WebM));
        assert_eq!(type_supported("audio/webm; codecs=\"opus\"; channels=2"), Some(Container::WebM));
        assert_eq!(type_supported("audio/webm; codecs=\"opus\"; channels=99"), None);
        assert_eq!(type_supported("video/webm; codecs=\"vp9\"; eotf=bt709"), Some(Container::WebM));
        assert_eq!(type_supported("video/webm; codecs=\"vp9\"; eotf=catavision"), None);
        assert_eq!(type_supported("video/webm; codecs=\"vp09.02.51.10\""), None);
        assert_eq!(type_supported("audio/webm; codecs=\"opus\""), Some(Container::WebM));
        assert_eq!(type_supported("audio/webm; codecs=vorbis"), Some(Container::WebM));
        assert_eq!(type_supported("video/mp4; codecs=\"vp09.00.10.08\""), Some(Container::Mp4));
        assert_eq!(type_supported("video/mp4; codecs=\"vp08.00.41.08\""), Some(Container::Mp4));
        assert_eq!(type_supported("audio/mp4; codecs=\"opus\""), Some(Container::Mp4));
        assert_eq!(type_supported("video/mp4; codecs=\"avc1.4d401e\""), None);
        assert_eq!(type_supported("audio/mp4; codecs=\"mp4a.40.2\""), None);
        assert_eq!(type_supported("video/mp4"), None);
        assert_eq!(type_supported("video/webm; codecs=\"av01.0.05M.08\""), None);
        assert_eq!(type_supported("video/x-flv"), None);
        assert_eq!(type_supported(""), None);
    }

    #[test]
    fn webm_segments_fill_the_track_buffers() {
        let (init, clusters) = split_webm(CLIP_OPUS);
        assert_eq!(clusters.len(), 2);
        let mut ms = source(Container::WebM);
        assert!(!ms.initialized());
        assert!(append(&mut ms, &init).unwrap().first_init);
        assert!(ms.initialized());
        // The init segment's Duration (2 s) becomes the duration.
        assert!((ms.duration() - 2.0).abs() < 0.02, "{}", ms.duration());
        assert!(ms.buffered().is_empty());
        let (codec, size, video) = ms.video_track().unwrap();
        assert_eq!((codec, size), (VideoCodec::Vp8, (64, 48)));
        let (audio_info, audio) = ms.audio_track().unwrap();
        assert_eq!(audio_info.channels, 2);
        // The second Cluster first: [1, 2) of video and the last Opus
        // packet: the SourceBuffer has where both are.
        append(&mut ms, &clusters[1]).unwrap();
        assert_eq!(round(&ms.buffered_of(1)), [(1.001, 1.021)]);
        assert_eq!(video.times().len(), 10);
        append(&mut ms, &clusters[0]).unwrap();
        assert_eq!(video.times().len(), 20);
        // Video [0, 2), audio [0, ~1.01): the SourceBuffer has their intersection.
        assert_eq!(round(&video.ranges()), [(0.0, 2.0)]);
        let a = audio.ranges();
        assert_eq!(a.len(), 1);
        assert!(a[0].0 == 0.0 && (a[0].1 - 1.01).abs() < 0.02, "{a:?}");
        assert_eq!(round(&ms.buffered()), round(&a));
        // endOfStream: the last ranges reach the highest end time.
        ms.end_of_stream(None);
        assert_eq!(ms.ready_state(), ReadyState::Ended);
        assert_eq!(round(&ms.buffered()), [(0.0, 2.0)]);
        assert_eq!(ms.events, ["sourceopen", "sourceended"]);
        ms.reopen();
        assert_eq!(ms.ready_state(), ReadyState::Open);
    }

    #[test]
    fn appending_again_replaces_frames() {
        let (init, clusters) = split_webm(CLIP_OPUS);
        let mut ms = source(Container::WebM);
        append(&mut ms, &init).unwrap();
        append(&mut ms, &clusters[0]).unwrap();
        append(&mut ms, &clusters[1]).unwrap();
        let (_, _, video) = ms.video_track().unwrap();
        let times = video.times();
        // The same media again: the overlapped frames are replaced, not doubled.
        append(&mut ms, &clusters[0]).unwrap();
        append(&mut ms, &clusters[1]).unwrap();
        assert_eq!(video.times(), times);
        assert!(video.take_removed().is_some());
    }

    #[test]
    fn timestamp_offset_and_sequence_mode() {
        let (init, clusters) = split_webm(CLIP_OPUS);
        let mut ms = source(Container::WebM);
        append(&mut ms, &init).unwrap();
        // timestampOffset shifts the frames.
        ms.with_buffer(1, |b| b.set_timestamp_offset(10.0));
        append(&mut ms, &clusters[1]).unwrap();
        let (_, _, video) = ms.video_track().unwrap();
        assert_eq!(round(&video.ranges()), [(11.0, 12.0)]);
        // Frames past the duration extend it.
        assert!((ms.duration() - 12.0).abs() < 1e-6, "{}", ms.duration());
        // Sequence mode: the next group starts where the last one ended,
        // whatever its own timestamps; the offset follows.
        ms.with_buffer(1, |b| b.set_sequence(true));
        append(&mut ms, &clusters[0]).unwrap();
        let v = round(&video.ranges());
        assert_eq!(v, [(11.0, 13.0)], "{v:?}");
        let offset = ms.with_buffer(1, |b| b.timestamp_offset).unwrap();
        assert!((offset - 12.0).abs() < 1e-6, "{offset}");
        // remove() drops a range (and the frames that depend on it, up to
        // the next key frame: there is none after 12.5, so all to the end).
        ms.remove(1, 12.5, 12.6);
        assert_eq!(round(&video.ranges()), [(11.0, 12.5)]);
    }

    #[test]
    fn append_window_and_random_access_points() {
        let (init, clusters) = split_webm(CLIP_OPUS);
        let mut ms = source(Container::WebM);
        append(&mut ms, &init).unwrap();
        // Frames before 0.35 s are dropped; the video then waits for a key
        // frame (1 s), the audio takes every packet from 0.35 s on.
        ms.with_buffer(1, |b| b.set_append_window(0.35, f64::INFINITY));
        append(&mut ms, &clusters[0]).unwrap();
        append(&mut ms, &clusters[1]).unwrap();
        let (_, _, video) = ms.video_track().unwrap();
        let (_, audio) = ms.audio_track().unwrap();
        assert_eq!(round(&video.ranges()), [(1.0, 2.0)]);
        assert!(audio.times()[0] >= 0.35 && audio.times()[0] < 0.4, "{:?}", audio.times());
    }

    #[test]
    fn fragmented_mp4_segments() {
        let (init, segments) = split_mp4(FRAG_MP4);
        assert_eq!(segments.len(), 2);
        let mut ms = source(Container::Mp4);
        assert!(append(&mut ms, &init).unwrap().first_init);
        let (codec, size, video) = ms.video_track().unwrap();
        assert_eq!((codec, size), (VideoCodec::Vp9, (64, 48)));
        assert!(ms.audio_track().is_some());
        for s in &segments {
            append(&mut ms, s).unwrap();
        }
        assert_eq!(video.times().len(), 20);
        let v = video.ranges();
        assert!(v.len() == 1 && v[0].0 == 0.0 && (v[0].1 - 2.0).abs() < 0.01, "{v:?}");
        // 2 s of audio too.
        let b = ms.buffered();
        assert!(b.len() == 1 && b[0].0 == 0.0 && (b[0].1 - 2.0).abs() < 0.03, "{b:?}");
    }

    #[test]
    fn errors_are_reported_not_panics() {
        let (init, clusters) = split_webm(CLIP_OPUS);
        // A media segment before any init segment: a WebM Cluster outside a
        // Segment is skipped (nothing to say it is one); an MP4 `moof`
        // without a `moov` is an error.
        let mut ms = source(Container::WebM);
        append(&mut ms, &clusters[0]).unwrap();
        assert!(!ms.initialized());
        let mut ms2 = source(Container::Mp4);
        let (_, segments) = split_mp4(FRAG_MP4);
        assert!(append(&mut ms2, &segments[0]).is_err());
        // Bytes that are not boxes at all (a player probing with zeros
        // waits for this error).
        let mut zeros = source(Container::Mp4);
        assert!(append(&mut zeros, &[0; 100]).is_err());
        // Garbage after a good init segment: an error, and the parser is
        // reset so the next good segment still appends.
        let mut ms = source(Container::WebM);
        append(&mut ms, &init).unwrap();
        assert!(append(&mut ms, &[0u8; 16]).is_err());
        append(&mut ms, &clusters[0]).unwrap();
        assert_eq!(ms.video_track().unwrap().2.times().len(), 10);
        // An MP4 init segment in a WebM SourceBuffer, and random bytes.
        let mut ms3 = source(Container::WebM);
        assert!(append(&mut ms3, &FRAG_MP4[..200]).is_err() || !ms3.initialized());
        let mut seed = 7u32;
        for _ in 0..200 {
            let mut bytes = CLIP_OPUS.to_vec();
            for _ in 0..8 {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                let at = seed as usize % bytes.len();
                bytes[at] ^= (seed >> 16) as u8 | 1;
            }
            let mut ms = source(Container::WebM);
            let _ = append(&mut ms, &bytes);
            let _ = ms.buffered();
        }
    }

    #[test]
    fn duration_setter_and_seekable() {
        let (init, clusters) = split_webm(CLIP_OPUS);
        let mut ms = source(Container::WebM);
        append(&mut ms, &init).unwrap();
        append(&mut ms, &clusters[0]).unwrap();
        // Below a buffered frame's start: refused.
        assert_eq!(ms.set_duration(0.5), Err("InvalidStateError"));
        ms.set_duration(f64::INFINITY).unwrap();
        assert_eq!(round(&ms.seekable()), [(0.0, 1.0)]);
        ms.set_live_seekable(Some((0.0, 30.0)));
        assert_eq!(round(&ms.seekable()), [(0.0, 30.0)]);
        ms.set_duration(5.0).unwrap();
        assert_eq!(ms.seekable(), [(0.0, 5.0)]);
        ms.detach();
        assert!(ms.duration().is_nan());
        assert_eq!(ms.ready_state(), ReadyState::Closed);
        assert!(ms.buffer_ids().is_empty());
        assert_eq!(ms.events.last(), Some(&"sourceclose"));
    }
}
