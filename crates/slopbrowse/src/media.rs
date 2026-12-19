//! `<video>` and `<audio>` playback, with sound.
//!
//! The pieces, from the network to the screen and the speakers:
//!
//! * [`demux`]: a fetched file (WebM, or MP4 with `vp08`/`vp09` samples) is
//!   split into the packets of its first VP8 or VP9 video track and of its
//!   first Opus or Vorbis audio track (Opus only in MP4) with
//!   `slop_media::webm` or `slop_media::mp4`.
//! * [`FrameStore`]: the packets of one track in time order, which the
//!   decoding threads read forward with [`Cursor`]s: a whole file's, or a
//!   Media Source Extensions track buffer that the page fills while it
//!   plays ([`crate::mse`]); a thread that runs out of frames before the
//!   store's end waits for more.
//! * [`Player`]: a background thread decodes the video packets in order
//!   (`slop_media::vp8` or `slop_media::vp9`), converts each picture to
//!   RGBA and hands it over through a small bounded queue
//!   ([`QUEUE_FRAMES`]), so decoding runs ahead of presentation by a few
//!   frames only. A seek restarts decoding at the key frame before the
//!   target and drops the frames before it.
//! * [`Sound`]: another thread decodes the audio packets
//!   (`slop_media::opus` or `slop_media::vorbis`), puts the channels in
//!   WAVE order, changes their speed to the `playbackRate` ([`Speed`]:
//!   WSOLA time stretching from [`crate::timestretch`], which keeps the
//!   pitch, or resampling when `preservesPitch` is false) and pushes them
//!   into an [`AudioOutput`] (the platform device, or a null sink that
//!   keeps time without one), keeping about [`AUDIO_QUEUE_SECONDS`] queued.
//!   A seek flushes the output and restarts decoding a little before the
//!   target (Opus pre-roll, Vorbis overlap), dropping the samples before
//!   it; so does a change of `playbackRate` (at the current position).
//! * [`MediaClock`]: the media timeline's current position. While sound
//!   plays, the audio output is its master ([`ClockSource`]): the position
//!   is the sample being heard, mapped back through the speed change
//!   ([`RateMap`]), and video frames follow it, so they play at the rate
//!   too. Without an audio track, with a `playbackRate` outside
//!   [`MIN_AUDIBLE_RATE`]..=[`MAX_AUDIBLE_RATE`] (muted, as in Chrome and
//!   Firefox), or once the audio has played out (a track shorter than the
//!   video), it follows the wall clock, at the rate, from the last
//!   position known.
//! * [`Presenter`]: which decoded frame shows when, following the clock
//!   ([`SharedClock`], readable from any thread). In the window it runs on
//!   a thread of its own per video and hands each frame, as it comes due,
//!   to a [`FrameSink`] (the window's), so video keeps playing at its
//!   frame rate while the page's scripts run a long task, as a browser's
//!   compositor does. Without a sink (`--screenshot`, tests) the script
//!   thread's ticks present and [`Element::take_frame`] gives the frames.
//! * [`Element`]: the state of one `HTMLMediaElement` (HTML Living Standard
//!   4.8.11 "Media elements"): `networkState`, `readyState`, `paused`,
//!   `ended`, `seeking`, the current position, and the events that state
//!   changes fire. The script thread's [`crate::script::ScriptHost`] keeps
//!   one per element and calls [`Element::tick`] when it is due; it starts,
//!   stops and seeks the clock and the presenter, and the frame to show
//!   goes to the window as the element's picture, like a canvas bitmap. An
//!   element attached to a MediaSource ([`Source::MediaSource`])
//!   gets its metadata, duration and readyState from it (MSE "HTMLMediaElement extensions" and "SourceBuffer monitoring")
//!   and starts decoding only once the position is buffered.
//!
//! Set `SLOP_DEBUG_AUDIO=1` to log on stderr when an audio output opens
//! (backend and device format) and how much sound is pushed to it, and
//! `SLOP_DEBUG_VIDEO=1` to log each video frame shown (with the thread
//! that showed it) and each window paint for new frames.
//!
//! Spec references are to the HTML Living Standard, section 4.8.11, unless
//! said otherwise.

use crate::audio::{AudioError, AudioOutput, AudioSink, Resampler};
use crate::mse::{MediaSource, ReadyState};
use crate::timestretch::TimeStretcher;
use slop_image::Image;
use slop_media::codec::ExternalCodec;
use slop_net::Client;
use slop_url::Url;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Largest media file fetched whole. Playback keeps the file's packets in
/// memory; streaming with byte ranges is for later (MSE).
pub const MAX_MEDIA_BYTES: usize = 256 << 20;
/// Decoded frames waiting to be shown, at most.
pub const QUEUE_FRAMES: usize = 4;
/// `timeupdate` fires every 15 to 250 ms while playing (4.8.11.8): we use 250.
const TIMEUPDATE_INTERVAL: Duration = Duration::from_millis(250);
/// How often to look again while waiting for the network or the decoder.
const POLL: Duration = Duration::from_millis(15);
/// Largest picture we decode (either side), to bound memory.
const MAX_SIDE: usize = 8192;
/// Decoded sound kept queued in the audio output, ahead of what is heard.
pub const AUDIO_QUEUE_SECONDS: f64 = 0.75;
/// The slowest `playbackRate` that plays sound; slower rates are muted and
/// run on the wall clock (as Chrome and Firefox do).
pub const MIN_AUDIBLE_RATE: f64 = crate::timestretch::MIN_RATE;
/// The fastest `playbackRate` that plays sound.
pub const MAX_AUDIBLE_RATE: f64 = crate::timestretch::MAX_RATE;
/// Opus decoders need this much audio before a seek target to converge
/// (RFC 7845 section 4.6 recommends at least 80 ms).
const OPUS_PRE_ROLL: f64 = 0.08;
/// MSE: a position this little before a buffered range counts as in it
/// (decoding starts at the range's first frame), so small gaps between
/// appended segments do not stall playback.
const MSE_GAP: f64 = 0.1;
/// MSE: buffered data this far past the position is HAVE_FUTURE_DATA;
/// this far, HAVE_ENOUGH_DATA (4.8.11.7 leaves the amounts to us).
const MSE_FUTURE: f64 = 0.04;
const MSE_ENOUGH: f64 = 1.0;

// networkState values (4.8.11.4).
pub const NETWORK_EMPTY: u8 = 0;
pub const NETWORK_IDLE: u8 = 1;
pub const NETWORK_LOADING: u8 = 2;
pub const NETWORK_NO_SOURCE: u8 = 3;
// readyState values (4.8.11.7).
pub const HAVE_NOTHING: u8 = 0;
pub const HAVE_METADATA: u8 = 1;
pub const HAVE_CURRENT_DATA: u8 = 2;
pub const HAVE_FUTURE_DATA: u8 = 3;
pub const HAVE_ENOUGH_DATA: u8 = 4;
// MediaError codes (4.8.11.1).
pub const MEDIA_ERR_NETWORK: u8 = 2;
pub const MEDIA_ERR_DECODE: u8 = 3;
pub const MEDIA_ERR_SRC_NOT_SUPPORTED: u8 = 4;

/// `canPlayType()` (4.8.11.3): "probably", "maybe" or "". Only what we can
/// decode is advertised: WebM with VP8 or VP9 video and Opus or Vorbis
/// audio, `audio/webm` with Opus or Vorbis, and MP4 with `vp08`/`vp09`
/// video. Plain `video/mp4` is usually
/// H.264, which we do not decode, so it gets "".
pub fn can_play_type(mime: &str) -> &'static str {
    let mut parts = mime.split(';');
    let essence = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    let mut codecs: Option<Vec<String>> = None;
    for p in parts {
        if let Some((_, v)) = p.split_once('=').filter(|(k, _)| k.trim().eq_ignore_ascii_case("codecs")) {
            let v = v.trim().trim_matches('"');
            codecs = Some(v.split(',').map(|c| c.trim().to_ascii_lowercase()).filter(|c| !c.is_empty()).collect());
        }
    }
    let webm = essence == "video/webm";
    let mp4 = essence == "video/mp4";
    // AAC in MP4 (also as `audio/aac`-less `audio/mp4`), where the system decodes it.
    if essence == "audio/mp4" || essence == "audio/x-m4a" {
        return match codecs {
            None if crate::sysdec::supports(ExternalCodec::Aac) => "maybe",
            Some(c) if !c.is_empty() && c.iter().all(|c| aac_codec_string(c)) => "probably",
            _ => "",
        };
    }
    if essence == "audio/webm" {
        return match codecs {
            None => "maybe",
            Some(c) if !c.is_empty() && c.iter().all(|c| c == "opus" || c == "vorbis") => "probably",
            Some(_) => "",
        };
    }
    // Ogg: sound only (Opus or Vorbis); Theora video is not decoded.
    if essence == "audio/ogg" || essence == "application/ogg" {
        return match codecs {
            None => "maybe",
            Some(c) if !c.is_empty() && c.iter().all(|c| c == "opus" || c == "vorbis") => "probably",
            Some(_) => "",
        };
    }
    if !webm && !mp4 {
        return "";
    }
    let Some(codecs) = codecs else {
        // Plain `video/mp4` is usually H.264.
        return if webm || crate::sysdec::supports(ExternalCodec::H264) { "maybe" } else { "" };
    };
    let video = |c: &str| {
        c == "vp8" || c == "vp9" || c == "vp8.0" || c == "vp9.0" || c.starts_with("vp08.") ||
            // vp09.PP.LL.DD...: profile 0, 8-bit only (VP9 codec ISO-BMFF binding, "Codecs Parameter String").
            (c.starts_with("vp09.00.") && c.split('.').nth(3).is_none_or(|d| d == "08"))
            || av1_codec_string(c)
    };
    let audio = |c: &str| webm && (c == "opus" || c == "vorbis");
    if codecs.iter().any(|c| video(c)) && codecs.iter().all(|c| video(c) || audio(c)) {
        return "probably";
    }
    // MP4 with H.264 / HEVC / AV1 and AAC, where the system decodes them.
    if mp4 && !codecs.is_empty() && codecs.iter().all(|c| h264_codec_string(c) || hevc_codec_string(c) || av1_codec_string(c) || aac_codec_string(c)) {
        return "probably";
    }
    ""
}

/// An RFC 6381 codec string for AV1 (`av01.0.LLT.08`: Main profile 0, 8-bit 4:2:0).
pub fn av1_codec_string(codec: &str) -> bool {
    codec.starts_with("av01.0.")
        && codec.split('.').nth(3).is_none_or(|d| d == "08")
        && crate::sysdec::supports_av1()
}

/// An RFC 6381 codec string for HEVC (`hvc1.1.*` / `hev1.1.*`: Main profile, 8-bit).
pub fn hevc_codec_string(codec: &str) -> bool {
    (codec.starts_with("hvc1.1.") || codec.starts_with("hev1.1.")) && crate::sysdec::supports_hevc()
}

/// An RFC 6381 codec string for H.264 that the system decodes: `avc1` or
/// `avc3` with a profile we can show (8-bit 4:2:0: Baseline 66, Main 77,
/// Extended 88, High 100), `avc1.PPCCLL` in hex.
pub fn h264_codec_string(codec: &str) -> bool {
    let Some(rest) = codec.strip_prefix("avc1.").or_else(|| codec.strip_prefix("avc3.")) else { return false };
    let profile = rest.get(..2).and_then(|p| u8::from_str_radix(p, 16).ok());
    rest.len() == 6 && profile.is_some_and(|p| matches!(p, 66 | 77 | 88 | 100)) && crate::sysdec::supports(ExternalCodec::H264)
}

/// An RFC 6381 codec string for AAC that the system decodes: MPEG-4 audio
/// (`mp4a.40`) object types 2 (LC), 5 (SBR) and 29 (PS), and MPEG-2 AAC LC
/// (`mp4a.67`).
pub fn aac_codec_string(codec: &str) -> bool {
    matches!(codec, "mp4a.40.2" | "mp4a.40.02" | "mp4a.40.5" | "mp4a.40.05" | "mp4a.40.29" | "mp4a.67") && crate::sysdec::supports(ExternalCodec::Aac)
}

/// The video codecs we play.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    Vp8,
    Vp9,
    /// H.264, decoded by the system (`sysdec.rs`): the
    /// `AVCDecoderConfigurationRecord` of the track's `avcC` box.
    H264(Arc<Vec<u8>>),
    /// AV1, decoded via hardware `av1_cuvid`/`av1_qsv` (or `libdav1d` fallback).
    Av1,
    /// HEVC / H.265, decoded via hardware `hevc_cuvid`/`hevc_qsv`/`hevc_v4l2m2m`
    /// (or `hevc` fallback): the `HEVCDecoderConfigurationRecord` of `hvcC`.
    Hevc(Arc<Vec<u8>>),
}

impl VideoCodec {
    /// Frames are stored in another order than they are shown in.
    fn reorders(&self) -> bool {
        matches!(self, VideoCodec::H264(_) | VideoCodec::Hevc(_) | VideoCodec::Av1)
    }
}

/// Codec configuration carried by a [`Packet`] when MSE appends a new
/// initialization segment (e.g. an adaptive H.264 resolution switch or
/// `SourceBuffer.changeType()`). `None` keeps the track's initial codec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PacketCodec {
    Video(VideoCodec),
    Aac(Arc<Vec<u8>>),
}

/// One compressed frame. VP8 and VP9 have no reordering: decode order is
/// presentation order. H.264 frames carry their decode time too.
#[derive(Debug, Clone)]
pub struct Packet {
    /// Decode time in seconds, where frames are stored in another order
    /// than they are shown in (H.264 with B-frames). `None`: the same.
    pub dts: Option<f64>,
    /// Presentation time in seconds.
    pub pts: f64,
    pub keyframe: bool,
    /// Audio: seconds of decoded sound to drop from the packet's end
    /// (Matroska `DiscardPadding`, the padding of the last Opus packet).
    pub discard: f64,
    pub data: Vec<u8>,
    /// Optional per-packet codec/configuration for mid-stream MSE switches.
    pub codec: Option<PacketCodec>,
}

/// A video track ready to decode.
#[derive(Debug, Clone)]
pub struct VideoTrack {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub packets: Vec<Packet>,
}

/// How an audio track is coded, with what its decoder needs to start.
#[derive(Debug, Clone)]
pub enum AudioCodec {
    /// Opus in Vorbis channel order: mono or stereo (channel mapping family
    /// 0) or up to 8 channels (family 1, multistream, RFC 7845 5.1.1.2);
    /// the `OpusHead` gives the streams, the channel mapping and the output
    /// gain (the pre-skip is already in the packet times).
    Opus(slop_media::opus::OpusHead),
    /// Vorbis: the identification, comment and setup headers.
    Vorbis(Box<[Vec<u8>; 3]>),
    /// AAC, decoded by the system (`sysdec.rs`): the `AudioSpecificConfig`.
    Aac(Arc<Vec<u8>>),
}

/// An audio track ready to decode. A packet's time is that of the first
/// sample it decodes to. For Opus the codec delay is already taken off, so
/// the pre-skip samples at the start fall before 0 and are dropped like
/// any other sample before the start position (RFC 7845 section 4.2).
#[derive(Debug, Clone)]
pub struct AudioTrack {
    pub codec: AudioCodec,
    /// Decoded sample rate (48 kHz for Opus).
    pub rate: u32,
    pub channels: u16,
    /// How far before a seek target decoding starts.
    pub pre_roll: f64,
    pub packets: Vec<Packet>,
}

impl AudioTrack {
    /// What the audio decoder needs besides the packets.
    pub fn info(&self) -> AudioInfo {
        AudioInfo { codec: self.codec.clone(), rate: self.rate, channels: self.channels, pre_roll: self.pre_roll }
    }
}

/// How an audio track decodes: codec, decoded rate and channels, and the
/// pre-roll a seek needs.
#[derive(Debug, Clone)]
pub struct AudioInfo {
    pub codec: AudioCodec,
    pub rate: u32,
    pub channels: u16,
    pub pre_roll: f64,
}

/// What [`demux`] found in a file.
#[derive(Debug)]
pub struct Media {
    /// In seconds; infinite when unknown.
    pub duration: f64,
    pub video: Option<Arc<VideoTrack>>,
    /// The first audio track we decode, if any.
    pub audio: Option<Arc<AudioTrack>>,
    /// The file has an audio track (one we decode or not).
    pub has_audio: bool,
}

/// Split Vorbis `CodecPrivate`: the three headers in Xiph lacing (the
/// Matroska codec mapping for `A_VORBIS`: a count byte of 2, two laced
/// sizes, then the headers back to back).
pub fn split_xiph_headers(data: &[u8]) -> Option<[Vec<u8>; 3]> {
    let (&count, mut rest) = data.split_first()?;
    if count != 2 {
        return None;
    }
    let mut sizes = [0usize; 2];
    for size in &mut sizes {
        loop {
            let (&b, tail) = rest.split_first()?;
            rest = tail;
            *size += usize::from(b);
            if b != 255 {
                break;
            }
        }
    }
    if sizes[0] + sizes[1] > rest.len() {
        return None;
    }
    let (a, rest) = rest.split_at(sizes[0]);
    let (b, c) = rest.split_at(sizes[1]);
    Some([a.to_vec(), b.to_vec(), c.to_vec()])
}

/// An `OpusHead` from an MP4 `dOps` box body ("Encapsulation of Opus in
/// ISO Base Media File Format" 4.3.2: like `OpusHead` without the magic,
/// big-endian).
pub fn opus_head_from_dops(d: &[u8]) -> Option<slop_media::opus::OpusHead> {
    if d.len() < 11 || d[0] != 0 {
        return None;
    }
    let mut head = b"OpusHead".to_vec();
    head.push(1);
    head.push(d[1]);
    head.extend_from_slice(&[d[3], d[2]]);
    head.extend_from_slice(&[d[7], d[6], d[5], d[4]]);
    head.extend_from_slice(&[d[9], d[8]]);
    head.extend_from_slice(&d[10..]);
    slop_media::opus::OpusHead::parse(&head).ok()
}

/// The decoder setup of an MP4 AAC track from its `esds` box, where the
/// system decodes AAC, and the `AudioSpecificConfig` it holds.
pub fn aac_info(esds: &[u8]) -> Option<(AudioInfo, slop_media::codec::AacConfig)> {
    if !crate::sysdec::supports(ExternalCodec::Aac) {
        return None;
    }
    let config = slop_media::codec::audio_specific_config(esds)?;
    let aac = slop_media::codec::AacConfig::parse(config)?;
    // Two frames of 1024 (or, with SBR, 2048) samples.
    let pre_roll = 4096.0 / f64::from(aac.sample_rate.max(1));
    Some((AudioInfo { codec: AudioCodec::Aac(Arc::new(config.to_vec())), rate: aac.sample_rate, channels: aac.channels, pre_roll }, aac))
}

/// Vorbis channel order (Vorbis I specification section 4.3.9, also Opus
/// mapping families 0 and 1, RFC 7845 5.1.1.2) to the WAVE/SMPTE order `audio.rs` expects: for each
/// output channel, the input channel it takes.
pub fn vorbis_to_wave_order(channels: usize) -> Option<&'static [usize]> {
    Some(match channels {
        3 => &[0, 2, 1],                   // L C R -> FL FR FC
        5 => &[0, 2, 1, 3, 4],             // FL FC FR RL RR -> FL FR FC BL BR
        6 => &[0, 2, 1, 5, 3, 4],          // FL FC FR RL RR LFE -> FL FR FC LFE BL BR
        7 => &[0, 2, 1, 6, 5, 3, 4],       // FL FC FR SL SR RC LFE -> FL FR FC LFE BC SL SR
        8 => &[0, 2, 1, 7, 5, 6, 3, 4],    // FL FC FR SL SR RL RR LFE -> FL FR FC LFE BL BR SL SR
        _ => return None,                  // mono, stereo and quad match already
    })
}

/// Reorder interleaved samples in place from Vorbis to WAVE order.
fn reorder_channels(samples: &mut [f32], channels: usize) {
    let Some(order) = vorbis_to_wave_order(channels) else { return };
    let mut frame = [0.0f32; 8];
    for chunk in samples.chunks_exact_mut(channels) {
        frame[..channels].copy_from_slice(chunk);
        for (o, &i) in chunk.iter_mut().zip(order) {
            *o = frame[i];
        }
    }
}

/// Opus streams we play: channel mapping families 0 and 1, whose channels
/// are in Vorbis order (RFC 7845 5.1.1.1 and 5.1.1.2) and are put in WAVE
/// order like Vorbis ones. Family 255 (no defined order) and the
/// ambisonics families of RFC 8486 are left out.
fn opus_playable(head: &slop_media::opus::OpusHead) -> bool {
    head.channel_order() == slop_media::opus::ChannelOrder::Vorbis && head.channels <= 8
}

/// The decoder setup of a WebM audio track we decode (Opus with channel
/// mapping family 0 or 1, or Vorbis), and its codec delay in seconds (Matroska
/// `CodecDelay`, or the Opus pre-skip when that is missing).
pub fn audio_info_webm(t: &slop_media::webm::Track) -> Option<(AudioInfo, f64)> {
    if t.content_encoded {
        return None;
    }
    let (codec, rate, channels, delay, pre_roll) = match t.codec_id.as_str() {
        "A_OPUS" => {
            let head = slop_media::opus::OpusHead::parse(&t.codec_private).ok().filter(opus_playable)?;
            // CodecDelay is the pre-skip in ns; files without it still need
            // the pre-skip dropped.
            let delay = if t.codec_delay_ns > 0 { t.codec_delay_ns as f64 / 1e9 } else { f64::from(head.pre_skip) / 48_000.0 };
            let pre_roll = (t.seek_pre_roll_ns as f64 / 1e9).max(OPUS_PRE_ROLL);
            let channels = u16::from(head.channels);
            (AudioCodec::Opus(head), 48_000, channels, delay, pre_roll)
        }
        "A_VORBIS" => {
            let headers = split_xiph_headers(&t.codec_private)?;
            let id = slop_media::vorbis::Identification::parse(&headers[0]).ok()?;
            (AudioCodec::Vorbis(Box::new(headers)), id.sample_rate, u16::from(id.channels), 0.0, 0.0)
        }
        _ => return None,
    };
    Some((AudioInfo { codec, rate, channels, pre_roll }, delay))
}

fn audio_track_webm(t: &slop_media::webm::Track, frames: &[slop_media::webm::Frame]) -> Option<AudioTrack> {
    let (AudioInfo { codec, rate, channels, pre_roll }, delay) = audio_info_webm(t)?;
    let mut packets: Vec<Packet> = frames
        .iter()
        .filter(|f| f.track == t.number)
        .map(|f| Packet { dts: None, pts: f.timestamp_ns as f64 / 1e9 - delay, keyframe: true, discard: f.discard_padding_ns.unwrap_or(0).max(0) as f64 / 1e9, data: f.data.clone(), codec: None })
        .collect();
    packets.sort_by(|a, b| a.pts.total_cmp(&b.pts));
    Some(AudioTrack { codec, rate, channels, pre_roll, packets })
}

/// Why a file cannot be played: a `MediaError` code and a message.
pub type Failure = (u8, String);

fn unsupported(msg: impl Into<String>) -> Failure {
    (MEDIA_ERR_SRC_NOT_SUPPORTED, msg.into())
}

/// Split a whole file into what playback needs. WebM is recognised by its
/// EBML magic (RFC 8794 section 8), MP4 by an `ftyp` box (ISO/IEC 14496-12
/// 4.3).
pub fn demux(data: &[u8]) -> Result<Media, Failure> {
    if data.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        demux_webm(data)
    } else if data.get(4..8) == Some(b"ftyp") {
        demux_mp4(data)
    } else if data.starts_with(b"OggS") {
        demux_ogg(data)
    } else {
        Err(unsupported("not a WebM, MP4 or Ogg file"))
    }
}

/// An Ogg file's sound: its first Opus (RFC 7845) or Vorbis (Vorbis I
/// specification, appendix A) stream. Ogg gives a time (the granule
/// position) only per page, so packet times are counted up from what each
/// packet decodes to; the last page's position says where the sound ends,
/// which may be inside the last packet. Theora video is not decoded: a
/// file with a video stream is refused rather than played as sound only.
fn demux_ogg(data: &[u8]) -> Result<Media, Failure> {
    let all = slop_media::ogg::read_packets(data);
    let firsts: Vec<&slop_media::ogg::Packet> = all.iter().filter(|p| p.index == 0).collect();
    if firsts.iter().any(|p| p.data.starts_with(b"\x80theora")) {
        return Err(unsupported("video codec not supported: Theora"));
    }
    let Some(first) = firsts.iter().find(|p| p.data.starts_with(b"OpusHead") || p.data.starts_with(b"\x01vorbis")) else {
        return Err(unsupported("no Opus or Vorbis stream in the Ogg file"));
    };
    let stream: Vec<&slop_media::ogg::Packet> = all.iter().filter(|p| p.serial == first.serial).collect();
    // Samples at the end of the stream, by the last page that says.
    let end = stream.iter().rev().find_map(|p| p.granule_position.filter(|&g| g >= 0)).map(|g| g as f64);
    let track = if first.data.starts_with(b"OpusHead") {
        let head = slop_media::opus::OpusHead::parse(&first.data).ok().filter(opus_playable).ok_or_else(|| unsupported("opus: channel layout not supported"))?;
        let pre_skip = f64::from(head.pre_skip);
        let mut at = 0.0;
        let mut packets = Vec::new();
        // The second packet is the comment header.
        for p in stream.iter().skip(2) {
            let samples = slop_media::opus::packet_samples(&p.data).unwrap_or(0) as f64;
            packets.push(Packet { dts: None, pts: (at - pre_skip) / 48_000.0, keyframe: true, discard: 0.0, data: p.data.clone(), codec: None });
            at += samples;
        }
        if let (Some(last), Some(end)) = (packets.last_mut(), end) {
            last.discard = ((at - end) / 48_000.0).max(0.0);
        }
        let channels = u16::from(head.channels);
        AudioTrack { codec: AudioCodec::Opus(head), rate: 48_000, channels, pre_roll: OPUS_PRE_ROLL, packets }
    } else {
        let [Some(id), Some(comment), Some(setup)] = [0, 1, 2].map(|i| stream.get(i).map(|p| p.data.clone())) else {
            return Err(unsupported("vorbis: headers missing"));
        };
        let decoder = slop_media::vorbis::Decoder::new(&id, &comment, &setup).map_err(|e| unsupported(format!("vorbis: {e:?}")))?;
        let rate = f64::from(decoder.sample_rate().max(1));
        // A packet gives the overlap of its block with the one before: a
        // quarter of each (Vorbis I specification 4.3.8); the first, nothing.
        let (mut at, mut before) = (0.0, None::<usize>);
        let mut packets = Vec::new();
        for p in stream.iter().skip(3) {
            let Some(size) = decoder.packet_blocksize(&p.data) else { continue };
            packets.push(Packet { dts: None, pts: at / rate, keyframe: true, discard: 0.0, data: p.data.clone(), codec: None });
            at += before.map_or(0.0, |b| (b + size) as f64 / 4.0);
            before = Some(size);
        }
        if let (Some(last), Some(end)) = (packets.last_mut(), end) {
            last.discard = ((at - end) / rate).max(0.0);
        }
        AudioTrack { codec: AudioCodec::Vorbis(Box::new([id, comment, setup])), rate: decoder.sample_rate(), channels: decoder.channels() as u16, pre_roll: 0.0, packets }
    };
    if track.packets.is_empty() {
        return Err(unsupported("no sound in the Ogg file"));
    }
    let duration = match end {
        Some(end) => match &track.codec {
            AudioCodec::Opus(head) => (end - f64::from(head.pre_skip)) / 48_000.0,
            AudioCodec::Vorbis(_) | AudioCodec::Aac(_) => end / f64::from(track.rate.max(1)),
        },
        None => last_end(&track.packets),
    }
    .max(0.0);
    Ok(Media { duration, video: None, audio: Some(Arc::new(track)), has_audio: true })
}

/// The end of the last frame, when the container gives no duration.
fn last_end(packets: &[Packet]) -> f64 {
    let n = packets.len();
    match n {
        0 => 0.0,
        1 => packets[0].pts,
        _ => packets[n - 1].pts + (packets[n - 1].pts - packets[n - 2].pts).max(0.0),
    }
}

fn demux_webm(data: &[u8]) -> Result<Media, Failure> {
    use slop_media::webm::TrackKind;
    let file = slop_media::webm::parse(data).map_err(|e| unsupported(format!("webm: {e}")))?;
    let has_audio = file.tracks.iter().any(|t| t.kind == TrackKind::Audio);
    let videos: Vec<_> = file.tracks.iter().filter(|t| t.kind == TrackKind::Video).collect();
    let chosen = videos.iter().find_map(|t| {
        let codec = match t.codec_id.as_str() {
            "V_VP8" => VideoCodec::Vp8,
            "V_VP9" => VideoCodec::Vp9,
            "V_AV1" if crate::sysdec::supports_av1() => VideoCodec::Av1,
            _ => return None,
        };
        (!t.content_encoded).then_some((t, codec))
    });
    if chosen.is_none() && !videos.is_empty() {
        let ids: Vec<&str> = videos.iter().map(|t| t.codec_id.as_str()).collect();
        return Err(unsupported(format!("video codec not supported: {}", ids.join(", "))));
    }
    let video = chosen.map(|(t, codec)| {
        let mut packets: Vec<Packet> = file
            .frames
            .iter()
            .filter(|f| f.track == t.number)
            .map(|f| Packet { dts: None, pts: f.timestamp_ns.max(0) as f64 / 1e9, keyframe: f.keyframe, discard: 0.0, data: f.data.clone(), codec: None })
            .collect();
        packets.sort_by(|a, b| a.pts.total_cmp(&b.pts));
        let (w, h) = t.video.as_ref().map_or((0, 0), |v| (v.pixel_width as u32, v.pixel_height as u32));
        Arc::new(VideoTrack { codec, width: w, height: h, packets })
    });
    if video.is_none() && !has_audio {
        return Err(unsupported("no audio or video track"));
    }
    let audio = file
        .tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Audio)
        .find_map(|t| audio_track_webm(t, &file.frames))
        .filter(|a| !a.packets.is_empty())
        .map(Arc::new);
    let end = file.frames.iter().map(|f| f.timestamp_ns.max(0) as f64 / 1e9 + f.duration_ns.unwrap_or(0) as f64 / 1e9).fold(0.0, f64::max);
    let duration = match file.info.duration_ns {
        Some(d) if d.is_finite() && d > 0.0 => d / 1e9,
        _ => video.as_ref().map_or(end, |v| last_end(&v.packets).max(end)),
    };
    Ok(Media { duration, video, audio, has_audio })
}

fn demux_mp4(data: &[u8]) -> Result<Media, Failure> {
    use slop_media::mp4::{Codec, Demuxer, TrackKind};
    let (tracks, samples) = Demuxer::parse_all(data).map_err(|e| unsupported(e.to_string()))?;
    let has_audio = tracks.iter().any(|t| t.kind == TrackKind::Audio);
    let videos: Vec<_> = tracks.iter().filter(|t| t.kind == TrackKind::Video).collect();
    let chosen = videos.iter().find_map(|t| match t.codec() {
        Codec::Vp8 => Some((t, VideoCodec::Vp8)),
        Codec::Vp9 => Some((t, VideoCodec::Vp9)),
        // H.264 / HEVC / AV1 where the system/GPU decodes them.
        Codec::Avc if crate::sysdec::supports(ExternalCodec::H264) => t.config().map(|c| (t, VideoCodec::H264(Arc::new(c.data.clone())))),
        Codec::Hevc if crate::sysdec::supports_hevc() => t.config().map(|c| (t, VideoCodec::Hevc(Arc::new(c.data.clone())))),
        Codec::Av1 if crate::sysdec::supports_av1() => Some((t, VideoCodec::Av1)),
        _ => None,
    });
    if chosen.is_none() && !videos.is_empty() {
        return Err(unsupported("video codec not supported (vp08 and vp09 in MP4, and avc1 where the system decodes H.264)"));
    }
    let video = chosen.map(|(t, codec)| {
        let scale = f64::from(t.timescale.max(1));
        let mut packets: Vec<Packet> = samples
            .iter()
            .filter(|s| s.track_id == t.id)
            .map(|s| Packet { dts: Some(s.dts as f64 / scale), pts: s.pts.max(0) as f64 / scale, keyframe: s.keyframe, discard: 0.0, data: s.data.clone(), codec: None })
            .collect();
        packets.sort_by(|a, b| a.pts.total_cmp(&b.pts));
        let (w, h) = t.entry().and_then(|e| e.video).map_or((t.width, t.height), |v| (u32::from(v.width), u32::from(v.height)));
        Arc::new(VideoTrack { codec, width: w, height: h, packets })
    });
    if video.is_none() && !has_audio {
        return Err(unsupported("no audio or video track"));
    }
    // Opus in MP4: the pre-skip (normally also an edit list, which the
    // demuxer does not apply) is taken off the sample times.
    let audio = tracks.iter().filter(|t| t.kind == TrackKind::Audio && t.codec() == Codec::Opus).find_map(|t| {
        let head = opus_head_from_dops(&t.config()?.data).filter(opus_playable)?;
        let scale = f64::from(t.timescale.max(1));
        let delay = f64::from(head.pre_skip) / 48_000.0;
        let mut packets: Vec<Packet> = samples
            .iter()
            .filter(|s| s.track_id == t.id)
            .map(|s| Packet { dts: None, pts: s.pts as f64 / scale - delay, keyframe: true, discard: 0.0, data: s.data.clone(), codec: None })
            .collect();
        packets.sort_by(|a, b| a.pts.total_cmp(&b.pts));
        let channels = u16::from(head.channels);
        (!packets.is_empty()).then(|| Arc::new(AudioTrack { codec: AudioCodec::Opus(head), rate: 48_000, channels, pre_roll: OPUS_PRE_ROLL, packets }))
    });
    // AAC where the system decodes it. An AAC frame overlaps the one
    // before it, so decoding starts a couple of frames early.
    let audio = audio.or_else(|| {
        tracks.iter().filter(|t| t.kind == TrackKind::Audio && t.codec() == Codec::Mp4a).find_map(|t| {
            let (info, _) = aac_info(&t.config()?.data)?;
            let scale = f64::from(t.timescale.max(1));
            let mut packets: Vec<Packet> = samples.iter().filter(|s| s.track_id == t.id).map(|s| Packet { dts: None, pts: s.pts as f64 / scale, keyframe: true, discard: 0.0, data: s.data.clone(), codec: None }).collect();
            packets.sort_by(|a, b| a.pts.total_cmp(&b.pts));
            (!packets.is_empty()).then(|| Arc::new(AudioTrack { codec: info.codec, rate: info.rate, channels: info.channels, pre_roll: info.pre_roll, packets }))
        })
    });
    let duration = tracks
        .iter()
        .filter(|t| t.timescale > 0 && t.duration > 0 && t.duration != u64::MAX && t.duration != u64::from(u32::MAX))
        .map(|t| t.duration as f64 / f64::from(t.timescale))
        .fold(0.0, f64::max);
    let duration = if duration > 0.0 { duration } else { video.as_ref().map_or(0.0, |v| last_end(&v.packets)) };
    Ok(Media { duration, video, audio, has_audio })
}

/// Raw 8-bit planar YUV 4:2:0 video frame (BT.601 limited range) straight from
/// the VP8, VP9 or system H.264 decoder, ready for direct 3-plane `R8` GPU
/// upload without CPU YUV→RGBA conversion.
#[derive(Clone, Debug)]
pub struct Yuv420Frame {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    pub y_stride: usize,
    pub uv_stride: usize,
}

impl Yuv420Frame {
    /// Convert to 8-bit RGBA on the CPU (used for software fallback, native
    /// `controls` overlay, screenshots and tests).
    pub fn to_image(&self) -> Image {
        yuv420_to_image(
            [&self.y, &self.u, &self.v],
            [self.y_stride, self.uv_stride],
            self.width as usize,
            self.height as usize,
        )
    }

    /// Convert directly to an 8-bit RGBA image at `(dst_w, dst_h)` using
    /// fixed-point bilinear luma sampling and nearest chroma sampling, avoiding
    /// a full-resolution intermediate RGBA buffer and separable float resize.
    pub fn to_image_scaled(&self, dst_w: u32, dst_h: u32) -> Image {
        if dst_w == self.width && dst_h == self.height {
            return self.to_image();
        }
        let (sw, sh) = (self.width as usize, self.height as usize);
        let (dw, dh) = (dst_w as usize, dst_h as usize);
        if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
            return Image { width: dst_w, height: dst_h, rgba: vec![255; dw * dh * 4] };
        }
        let mut rgba = vec![255u8; dw * dh * 4];
        // Precompute horizontal source coordinates (16.8 fixed-point for Y, half-res index for UV).
        let x_lut: Vec<(usize, usize, i32, usize)> = (0..dw)
            .map(|dx| {
                let fx = ((dx as u64 * (sw as u64) * 256) / (dw as u64)).min(((sw - 1) as u64) * 256) as usize;
                let x0 = fx >> 8;
                let x1 = (x0 + 1).min(sw - 1);
                let xf = (fx & 0xff) as i32;
                (x0, x1, xf, x0 >> 1)
            })
            .collect();
        let y_plane = &self.y;
        let u_plane = &self.u;
        let v_plane = &self.v;
        let y_stride = self.y_stride;
        let uv_stride = self.uv_stride;
        for dy in 0..dh {
            let fy = ((dy as u64 * (sh as u64) * 256) / (dh as u64)).min(((sh - 1) as u64) * 256) as usize;
            let y0 = fy >> 8;
            let y1 = (y0 + 1).min(sh - 1);
            let yf = (fy & 0xff) as i32;
            let yrow0 = y0 * y_stride;
            let yrow1 = y1 * y_stride;
            let crow = (y0 >> 1) * uv_stride;
            let out_row = &mut rgba[dy * dw * 4..(dy + 1) * dw * 4];
            if yrow1 + sw <= y_plane.len() && crow + ((sw + 1) >> 1) <= u_plane.len().min(v_plane.len()) {
                let yr0 = &y_plane[yrow0..yrow0 + sw];
                let yr1 = &y_plane[yrow1..yrow1 + sw];
                let ur = &u_plane[crow..];
                let vr = &v_plane[crow..];
                for (out_px, &(x0, x1, xf, cx)) in out_row.chunks_exact_mut(4).zip(&x_lut) {
                    let y00 = i32::from(yr0[x0]);
                    let y01 = i32::from(yr0[x1]);
                    let y10 = i32::from(yr1[x0]);
                    let y11 = i32::from(yr1[x1]);
                    let top = (y00 << 8) + (y01 - y00) * xf;
                    let bot = (y10 << 8) + (y11 - y10) * xf;
                    let y_sample = (top + (((bot - top) * yf) >> 8) + 128) >> 8;
                    let y = (y_sample - 16) * 298;
                    let u = i32::from(ur[cx]) - 128;
                    let v = i32::from(vr[cx]) - 128;
                    out_px[0] = ((y + 409 * v + 128) >> 8).clamp(0, 255) as u8;
                    out_px[1] = ((y - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u8;
                    out_px[2] = ((y + 516 * u + 128) >> 8).clamp(0, 255) as u8;
                }
            } else {
                for (out_px, &(x0, _, _, cx)) in out_row.chunks_exact_mut(4).zip(&x_lut) {
                    let y = (i32::from(y_plane.get(yrow0 + x0).copied().unwrap_or(16)) - 16) * 298;
                    let u = i32::from(u_plane.get(crow + cx).copied().unwrap_or(128)) - 128;
                    let v = i32::from(v_plane.get(crow + cx).copied().unwrap_or(128)) - 128;
                    out_px[0] = ((y + 409 * v + 128) >> 8).clamp(0, 255) as u8;
                    out_px[1] = ((y - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u8;
                    out_px[2] = ((y + 516 * u + 128) >> 8).clamp(0, 255) as u8;
                }
            }
        }
        Image { width: dst_w, height: dst_h, rgba }
    }
}

/// Raw 8-bit semi-planar NV12 video frame (BT.601 limited range: `Y` plane +
/// interleaved `UV` plane) straight from hardware H.264 decoders (NVDEC / QSV /
/// V4L2), ready for direct 2-plane `R8` + `Rg8` GPU upload without CPU color
/// conversion or chroma de-interleaving.
#[derive(Clone, Debug)]
pub struct Nv12Frame {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub uv: Vec<u8>,
    pub y_stride: usize,
    pub uv_stride: usize,
}

impl Nv12Frame {
    /// Convert to 8-bit RGBA on the CPU (used for software fallback, native
    /// `controls` overlay, screenshots and PSNR tests).
    pub fn to_image(&self) -> Image {
        nv12_to_image(&self.y, self.y_stride, &self.uv, self.uv_stride, self.width as usize, self.height as usize)
    }

    /// Convert directly to an 8-bit RGBA image at `(dst_w, dst_h)` without
    /// a full-resolution intermediate RGBA buffer or separable float resize.
    pub fn to_image_scaled(&self, dst_w: u32, dst_h: u32) -> Image {
        if dst_w == self.width && dst_h == self.height {
            return self.to_image();
        }
        let (sw, sh) = (self.width as usize, self.height as usize);
        let (dw, dh) = (dst_w as usize, dst_h as usize);
        if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
            return Image { width: dst_w, height: dst_h, rgba: vec![255; dw * dh * 4] };
        }
        let mut rgba = vec![255u8; dw * dh * 4];
        let x_lut: Vec<(usize, usize, i32, usize)> = (0..dw)
            .map(|dx| {
                let fx = ((dx as u64 * (sw as u64) * 256) / (dw as u64)).min(((sw - 1) as u64) * 256) as usize;
                let x0 = fx >> 8;
                let x1 = (x0 + 1).min(sw - 1);
                let xf = (fx & 0xff) as i32;
                (x0, x1, xf, (x0 >> 1) * 2)
            })
            .collect();
        let y_plane = &self.y;
        let uv_plane = &self.uv;
        let y_stride = self.y_stride;
        let uv_stride = self.uv_stride;
        for dy in 0..dh {
            let fy = ((dy as u64 * (sh as u64) * 256) / (dh as u64)).min(((sh - 1) as u64) * 256) as usize;
            let y0 = fy >> 8;
            let y1 = (y0 + 1).min(sh - 1);
            let yf = (fy & 0xff) as i32;
            let yrow0 = y0 * y_stride;
            let yrow1 = y1 * y_stride;
            let crow = (y0 >> 1) * uv_stride;
            let out_row = &mut rgba[dy * dw * 4..(dy + 1) * dw * 4];
            if yrow1 + sw <= y_plane.len() && crow + ((sw + 1) & !1) <= uv_plane.len() {
                let yr0 = &y_plane[yrow0..yrow0 + sw];
                let yr1 = &y_plane[yrow1..yrow1 + sw];
                let uvr = &uv_plane[crow..];
                for (out_px, &(x0, x1, xf, uvx)) in out_row.chunks_exact_mut(4).zip(&x_lut) {
                    let y00 = i32::from(yr0[x0]);
                    let y01 = i32::from(yr0[x1]);
                    let y10 = i32::from(yr1[x0]);
                    let y11 = i32::from(yr1[x1]);
                    let top = (y00 << 8) + (y01 - y00) * xf;
                    let bot = (y10 << 8) + (y11 - y10) * xf;
                    let y_sample = (top + (((bot - top) * yf) >> 8) + 128) >> 8;
                    let y = (y_sample - 16) * 298;
                    let u = i32::from(uvr[uvx]) - 128;
                    let v = i32::from(uvr[uvx + 1]) - 128;
                    out_px[0] = ((y + 409 * v + 128) >> 8).clamp(0, 255) as u8;
                    out_px[1] = ((y - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u8;
                    out_px[2] = ((y + 516 * u + 128) >> 8).clamp(0, 255) as u8;
                }
            } else {
                for (out_px, &(x0, _, _, uvx)) in out_row.chunks_exact_mut(4).zip(&x_lut) {
                    let y = (i32::from(y_plane.get(yrow0 + x0).copied().unwrap_or(16)) - 16) * 298;
                    let u = i32::from(uv_plane.get(crow + uvx).copied().unwrap_or(128)) - 128;
                    let v = i32::from(uv_plane.get(crow + uvx + 1).copied().unwrap_or(128)) - 128;
                    out_px[0] = ((y + 409 * v + 128) >> 8).clamp(0, 255) as u8;
                    out_px[1] = ((y - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u8;
                    out_px[2] = ((y + 516 * u + 128) >> 8).clamp(0, 255) as u8;
                }
            }
        }
        Image { width: dst_w, height: dst_h, rgba }
    }
}

/// A decoded video frame delivered to the window presenter: raw YUV 4:2:0 or
/// NV12 planes when no CPU overlay was drawn over them (zero CPU colour
/// conversion on the GPU path), or straight RGBA otherwise.
#[derive(Clone)]
pub enum VideoPicture {
    Rgba(Image),
    Yuv420(Arc<Yuv420Frame>),
    Nv12(Arc<Nv12Frame>),
}

impl VideoPicture {
    pub fn size(&self) -> (u32, u32) {
        match self {
            VideoPicture::Rgba(img) => (img.width, img.height),
            VideoPicture::Yuv420(yuv) => (yuv.width, yuv.height),
            VideoPicture::Nv12(nv12) => (nv12.width, nv12.height),
        }
    }

    pub fn to_image(&self) -> Image {
        match self {
            VideoPicture::Rgba(img) => img.clone(),
            VideoPicture::Yuv420(yuv) => yuv.to_image(),
            VideoPicture::Nv12(nv12) => nv12.to_image(),
        }
    }
}

/// 8-bit semi-planar NV12 (BT.601, limited range) to RGBA, chroma upsampled by repetition.
pub fn nv12_to_image(y_plane: &[u8], y_stride: usize, uv_plane: &[u8], uv_stride: usize, width: usize, height: usize) -> Image {
    let mut rgba = vec![255u8; width * height * 4];
    if width == 0 || height == 0 {
        return Image { width: width as u32, height: height as u32, rgba };
    }
    let y_need = (height - 1) * y_stride + width;
    let uv_need = ((height - 1) >> 1) * uv_stride + ((width + 1) & !1);
    if y_plane.len() >= y_need && uv_plane.len() >= uv_need {
        for row in 0..height {
            let yr = &y_plane[row * y_stride..row * y_stride + width];
            let uvr = &uv_plane[(row >> 1) * uv_stride..];
            let out_row = &mut rgba[row * width * 4..(row + 1) * width * 4];
            let pairs = width >> 1;
            for p in 0..pairs {
                let u = i32::from(uvr[p * 2]) - 128;
                let v = i32::from(uvr[p * 2 + 1]) - 128;
                let cr = 409 * v + 128;
                let cg = -100 * u - 208 * v + 128;
                let cb = 516 * u + 128;
                let y0 = (i32::from(yr[p * 2]) - 16) * 298;
                let y1 = (i32::from(yr[p * 2 + 1]) - 16) * 298;
                let o = p * 8;
                out_row[o] = ((y0 + cr) >> 8).clamp(0, 255) as u8;
                out_row[o + 1] = ((y0 + cg) >> 8).clamp(0, 255) as u8;
                out_row[o + 2] = ((y0 + cb) >> 8).clamp(0, 255) as u8;
                out_row[o + 4] = ((y1 + cr) >> 8).clamp(0, 255) as u8;
                out_row[o + 5] = ((y1 + cg) >> 8).clamp(0, 255) as u8;
                out_row[o + 6] = ((y1 + cb) >> 8).clamp(0, 255) as u8;
            }
            if (width & 1) != 0 {
                let col = width - 1;
                let u = i32::from(uvr[(col >> 1) * 2]) - 128;
                let v = i32::from(uvr[(col >> 1) * 2 + 1]) - 128;
                let y = (i32::from(yr[col]) - 16) * 298;
                let o = col * 4;
                out_row[o] = ((y + 409 * v + 128) >> 8).clamp(0, 255) as u8;
                out_row[o + 1] = ((y - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u8;
                out_row[o + 2] = ((y + 516 * u + 128) >> 8).clamp(0, 255) as u8;
            }
        }
        return Image { width: width as u32, height: height as u32, rgba };
    }
    for row in 0..height {
        let (yrow, crow) = (row * y_stride, (row / 2) * uv_stride);
        for col in 0..width {
            let get = |p: &[u8], i: usize| i32::from(p.get(i).copied().unwrap_or(128));
            let y = (get(y_plane, yrow + col) - 16) * 298;
            let uv_idx = crow + (col / 2) * 2;
            let u = get(uv_plane, uv_idx) - 128;
            let v = get(uv_plane, uv_idx + 1) - 128;
            let o = (row * width + col) * 4;
            rgba[o] = ((y + 409 * v + 128) >> 8).clamp(0, 255) as u8;
            rgba[o + 1] = ((y - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u8;
            rgba[o + 2] = ((y + 516 * u + 128) >> 8).clamp(0, 255) as u8;
        }
    }
    Image { width: width as u32, height: height as u32, rgba }
}

/// 8-bit YUV 4:2:0 (BT.601, limited range: ITU-R BT.601-7 section 2.5.3)
/// to RGBA, chroma upsampled by repetition.
pub fn yuv420_to_image(planes: [&[u8]; 3], strides: [usize; 2], width: usize, height: usize) -> Image {
    let mut rgba = vec![255u8; width * height * 4];
    if width == 0 || height == 0 {
        return Image { width: width as u32, height: height as u32, rgba };
    }
    let y_need = (height - 1) * strides[0] + width;
    let c_need = ((height - 1) >> 1) * strides[1] + ((width + 1) >> 1);
    if planes[0].len() >= y_need && planes[1].len() >= c_need && planes[2].len() >= c_need {
        for row in 0..height {
            let yr = &planes[0][row * strides[0]..row * strides[0] + width];
            let crow = (row >> 1) * strides[1];
            let ur = &planes[1][crow..];
            let vr = &planes[2][crow..];
            let out_row = &mut rgba[row * width * 4..(row + 1) * width * 4];
            let pairs = width >> 1;
            for p in 0..pairs {
                let u = i32::from(ur[p]) - 128;
                let v = i32::from(vr[p]) - 128;
                let cr = 409 * v + 128;
                let cg = -100 * u - 208 * v + 128;
                let cb = 516 * u + 128;
                let y0 = (i32::from(yr[p * 2]) - 16) * 298;
                let y1 = (i32::from(yr[p * 2 + 1]) - 16) * 298;
                let o = p * 8;
                out_row[o] = ((y0 + cr) >> 8).clamp(0, 255) as u8;
                out_row[o + 1] = ((y0 + cg) >> 8).clamp(0, 255) as u8;
                out_row[o + 2] = ((y0 + cb) >> 8).clamp(0, 255) as u8;
                out_row[o + 4] = ((y1 + cr) >> 8).clamp(0, 255) as u8;
                out_row[o + 5] = ((y1 + cg) >> 8).clamp(0, 255) as u8;
                out_row[o + 6] = ((y1 + cb) >> 8).clamp(0, 255) as u8;
            }
            if (width & 1) != 0 {
                let col = width - 1;
                let u = i32::from(ur[col >> 1]) - 128;
                let v = i32::from(vr[col >> 1]) - 128;
                let y = (i32::from(yr[col]) - 16) * 298;
                let o = col * 4;
                out_row[o] = ((y + 409 * v + 128) >> 8).clamp(0, 255) as u8;
                out_row[o + 1] = ((y - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u8;
                out_row[o + 2] = ((y + 516 * u + 128) >> 8).clamp(0, 255) as u8;
            }
        }
        return Image { width: width as u32, height: height as u32, rgba };
    }
    for row in 0..height {
        let (yrow, crow) = (row * strides[0], (row / 2) * strides[1]);
        for col in 0..width {
            let get = |p: &[u8], i: usize| i32::from(p.get(i).copied().unwrap_or(128));
            let y = (get(planes[0], yrow + col) - 16) * 298;
            let u = get(planes[1], crow + col / 2) - 128;
            let v = get(planes[2], crow + col / 2) - 128;
            let o = (row * width + col) * 4;
            rgba[o] = ((y + 409 * v + 128) >> 8).clamp(0, 255) as u8;
            rgba[o + 1] = ((y - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u8;
            rgba[o + 2] = ((y + 516 * u + 128) >> 8).clamp(0, 255) as u8;
        }
    }
    Image { width: width as u32, height: height as u32, rgba }
}

// ----- Coded frames -------------------------------------------------------------------------

/// A place in a [`FrameStore`]: frames are ordered by presentation time,
/// then by when they were stored, and a cursor stands before the first
/// frame at or after it. Decoding threads read forward with cursors rather
/// than indexes, so frames can be added and removed under them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cursor {
    pts: f64,
    id: u64,
}

impl Cursor {
    /// Before every frame.
    pub const START: Cursor = Cursor { pts: f64::NEG_INFINITY, id: 0 };

    /// Right after the frame at this cursor.
    fn after(self) -> Cursor {
        Cursor { pts: self.pts, id: self.id.saturating_add(1) }
    }

    fn cmp(&self, other: &Cursor) -> std::cmp::Ordering {
        self.pts.total_cmp(&other.pts).then(self.id.cmp(&other.id))
    }
}

struct Stored {
    id: u64,
    /// Presentation end (start plus duration).
    end: f64,
    packet: Packet,
}

impl Stored {
    fn cursor(&self) -> Cursor {
        Cursor { pts: self.packet.pts, id: self.id }
    }
}

struct Frames {
    /// Sorted by [`Stored::cursor`].
    list: Vec<Stored>,
    next_id: u64,
    /// No more frames will come (a whole file, or `endOfStream()`).
    ended: bool,
    /// Buffered ranges, while still valid.
    ranges: Option<Vec<(f64, f64)>>,
    /// The `(min_pts, max_end)` range of frames removed since
    /// [`FrameStore::take_removed_and_head`] / [`FrameStore::take_removed`].
    removed: Option<(f64, f64)>,
    /// Highest frame end already handed to the decoding thread since the last
    /// seek (`video_start` / `audio_start`), so removals strictly in the future
    /// past what has been read do not force a re-seek.
    read_head: f64,
}

impl Default for Frames {
    fn default() -> Self {
        Frames { list: Vec::new(), next_id: 0, ended: false, ranges: None, removed: None, read_head: f64::NEG_INFINITY }
    }
}

/// What a decoding thread that reads a group of frames at a time finds.
pub enum Group {
    Frames(Vec<(Cursor, Packet)>),
    /// The group is not all there yet.
    Wait,
    /// Nothing, and nothing more will come.
    End,
}

/// What a decoding thread finds at its cursor.
pub enum Next {
    Frame(Cursor, Packet),
    /// Nothing yet: more frames may be appended.
    Wait,
    /// Nothing, and nothing more will come.
    End,
}

/// The coded frames of one track, in presentation order: a whole file's,
/// or the "track buffer" of a `SourceBuffer` (Media Source Extensions,
/// W3C MSE "coded frame processing"), which the page fills and trims while the
/// decoding thread reads it. Shared between the script thread and that
/// thread.
#[derive(Default)]
pub struct FrameStore {
    frames: Mutex<Frames>,
}

impl FrameStore {
    /// An empty store that frames will be appended to.
    pub fn new() -> Arc<FrameStore> {
        Arc::new(FrameStore::default())
    }

    /// The frames of a whole file (sorted by time), and nothing more.
    pub fn complete(packets: Vec<Packet>) -> Arc<FrameStore> {
        let ends: Vec<f64> = (0..packets.len()).map(|i| packets.get(i + 1).map_or(packets[i].pts, |n| n.pts.max(packets[i].pts))).collect();
        let list: Vec<Stored> = packets.into_iter().zip(ends).enumerate().map(|(i, (packet, end))| Stored { id: i as u64, end, packet }).collect();
        let next_id = list.len() as u64;
        Arc::new(FrameStore { frames: Mutex::new(Frames { list, next_id, ended: true, ranges: None, removed: None, read_head: f64::NEG_INFINITY }) })
    }

    /// Store a frame lasting until `end`, after any with the same time.
    pub fn insert(&self, packet: Packet, end: f64) {
        let mut f = lock(&self.frames);
        let id = f.next_id;
        f.next_id += 1;
        let at = f.list.partition_point(|s| s.packet.pts.total_cmp(&packet.pts) != std::cmp::Ordering::Greater);
        f.list.insert(at, Stored { id, end: end.max(packet.pts), packet });
        f.ranges = None;
    }

    /// The first frame at or after `from`.
    pub fn next(&self, from: Cursor) -> Next {
        let mut f = lock(&self.frames);
        let i = f.list.partition_point(|s| s.cursor().cmp(&from).is_lt());
        match f.list.get(i) {
            Some(s) => {
                let cursor = s.cursor();
                let packet = s.packet.clone();
                let end = s.end.max(packet.pts);
                f.read_head = f.read_head.max(end);
                Next::Frame(cursor, packet)
            }
            None if f.ended => Next::End,
            None => Next::Wait,
        }
    }

    /// The frames from the first at or after `from` up to the next key
    /// frame or codec/config change (at most `limit`): what a reordering
    /// decoder is given in decode order. Waits for the whole group while
    /// more frames may come.
    pub fn group(&self, from: Cursor, limit: usize) -> Group {
        let mut f = lock(&self.frames);
        let i = f.list.partition_point(|s| s.cursor().cmp(&from).is_lt());
        if i >= f.list.len() {
            return if f.ended { Group::End } else { Group::Wait };
        }
        let mut j = i + 1;
        while j < f.list.len()
            && !f.list[j].packet.keyframe
            && f.list[j].packet.codec == f.list[i].packet.codec
            && j - i < limit
        {
            j += 1;
        }
        if j == f.list.len() && !f.ended && j - i < limit {
            return Group::Wait;
        }
        let group_end = f.list[i..j].iter().map(|s| s.end.max(s.packet.pts)).fold(f64::NEG_INFINITY, f64::max);
        f.read_head = f.read_head.max(group_end);
        Group::Frames(f.list[i..j].iter().map(|s| (s.cursor(), s.packet.clone())).collect())
    }

    /// Where video decoding starts for a seek to `time`: the key frame at
    /// or before the frame showing then, and that frame. `None` while the
    /// store is empty.
    pub fn video_start(&self, time: f64) -> Option<(Cursor, Cursor)> {
        let mut f = lock(&self.frames);
        if f.list.is_empty() {
            return None;
        }
        let target = f.list.partition_point(|s| s.packet.pts <= time + 1e-6).saturating_sub(1);
        let start = f.list[..=target].iter().rposition(|s| s.packet.keyframe).unwrap_or(0);
        f.read_head = f.list[start].packet.pts;
        Some((f.list[start].cursor(), f.list[target].cursor()))
    }

    /// The video codec carried by the first frame at or after `from`, if any.
    pub fn video_codec_at(&self, from: Cursor) -> Option<VideoCodec> {
        let f = lock(&self.frames);
        let i = f.list.partition_point(|s| s.cursor().cmp(&from).is_lt());
        match f.list.get(i)?.packet.codec {
            Some(PacketCodec::Video(ref c)) => Some(c.clone()),
            _ => None,
        }
    }

    /// The AAC configuration carried by the first frame at or after `from`, if any.
    pub fn aac_config_at(&self, from: Cursor) -> Option<Arc<Vec<u8>>> {
        let f = lock(&self.frames);
        let i = f.list.partition_point(|s| s.cursor().cmp(&from).is_lt());
        match f.list.get(i)?.packet.codec {
            Some(PacketCodec::Aac(ref cfg)) => Some(cfg.clone()),
            _ => None,
        }
    }

    /// Where audio decoding starts for a seek to `time`: `pre_roll` before
    /// it, and one packet more so a Vorbis decoder has the block that
    /// overlaps the first one it outputs, without stepping back across a
    /// buffered-range gap into an earlier MSE range.
    pub fn audio_start(&self, time: f64, pre_roll: f64) -> Cursor {
        let mut f = lock(&self.frames);
        if f.list.is_empty() {
            return Cursor::START;
        }
        let at = f.list.partition_point(|s| s.packet.pts <= time + 1e-9);
        let mut i = if at > 0 && f.list[at - 1].end >= time - 0.5 {
            at - 1
        } else if at < f.list.len() {
            at
        } else {
            at - 1
        };
        let pre_target = time - pre_roll + 1e-9;
        let mut extra = 0usize;
        while i > 0 {
            let prev = &f.list[i - 1];
            let cur = &f.list[i];
            if cur.packet.pts - prev.end > 0.25 {
                break;
            }
            if cur.packet.pts <= pre_target {
                if extra >= 1 {
                    break;
                }
                extra += 1;
            }
            i -= 1;
        }
        f.read_head = f.list[i].packet.pts;
        f.list[i].cursor()
    }

    /// Remove the frames that start in `start..end`; with `until_key`, also
    /// those after them up to the next key frame, which depended on them
    /// (MSE "coded frame removal", and the end of "coded frame processing").
    /// Returns whether any went.
    pub fn remove(&self, start: f64, end: f64, until_key: bool) -> bool {
        let mut f = lock(&self.frames);
        let a = f.list.partition_point(|s| s.packet.pts < start);
        let b = f.list.partition_point(|s| s.packet.pts < end).max(a);
        if a == b {
            return false;
        }
        let mut c = b;
        while until_key && c < f.list.len() && !f.list[c].packet.keyframe {
            c += 1;
        }
        let gone_start = f.list[a].packet.pts;
        let gone_end = f.list[a..c].iter().map(|s| s.end).fold(f64::NEG_INFINITY, f64::max);
        f.list.drain(a..c);
        f.ranges = None;
        f.removed = Some(match f.removed {
            Some((s, e)) => (s.min(gone_start), e.max(gone_end)),
            None => (gone_start, gone_end),
        });
        true
    }

    /// The frame whose presentation interval holds `pts` and starts
    /// before it, as (start, end, key frame).
    pub fn covering(&self, pts: f64) -> Option<(f64, f64, bool)> {
        let f = lock(&self.frames);
        let i = f.list.partition_point(|s| s.packet.pts < pts);
        f.list[..i].iter().rev().take(64).find(|s| s.end > pts).map(|s| (s.packet.pts, s.end, s.packet.keyframe))
    }

    /// The time ranges the frames cover, merging gaps of up to one frame's
    /// duration (MSE leaves the tolerance to the user agent).
    pub fn ranges(&self) -> Vec<(f64, f64)> {
        let mut f = lock(&self.frames);
        if let Some(r) = &f.ranges {
            return r.clone();
        }
        let mut ranges: Vec<(f64, f64)> = Vec::new();
        for s in &f.list {
            let tolerance = (s.end - s.packet.pts).clamp(1e-3, 0.25);
            match ranges.last_mut() {
                Some(last) if s.packet.pts <= last.1 + tolerance => last.1 = last.1.max(s.end),
                _ => ranges.push((s.packet.pts, s.end)),
            }
        }
        f.ranges = Some(ranges.clone());
        ranges
    }

    /// The latest frame end stored, if any.
    pub fn highest_end(&self) -> Option<f64> {
        lock(&self.frames).list.iter().map(|s| s.end).reduce(f64::max)
    }

    /// The latest presentation time stored, if any.
    pub fn highest_pts(&self) -> Option<f64> {
        lock(&self.frames).list.last().map(|s| s.packet.pts)
    }

    /// Mark whether more frames may come.
    pub fn set_ended(&self, ended: bool) {
        lock(&self.frames).ended = ended;
    }

    /// The `(min_pts, max_end)` of frames removed since the last call, together
    /// with the decoder's current read head.
    pub fn take_removed_and_head(&self) -> (Option<(f64, f64)>, f64) {
        let mut f = lock(&self.frames);
        (f.removed.take(), f.read_head)
    }

    /// The latest end of the frames removed since the last call.
    #[cfg(test)]
    pub fn take_removed(&self) -> Option<f64> {
        lock(&self.frames).removed.take().map(|(_, e)| e)
    }

    pub fn len(&self) -> usize {
        lock(&self.frames).list.len()
    }


    /// The presentation times stored, in order (for tests).
    #[cfg(test)]
    pub fn times(&self) -> Vec<f64> {
        lock(&self.frames).list.iter().map(|s| s.packet.pts).collect()
    }
}

// ----- Decoding thread ------------------------------------------------------------------------

/// A decoded picture, ready to show at `pts`.
pub struct Decoded {
    /// Which seek it belongs to: frames of an older one are dropped.
    pub generation: u64,
    pub pts: f64,
    pub frame: VideoPicture,
}

enum Command {
    /// Decode so that the first frame sent is the one showing at `time`.
    Seek { time: f64, generation: u64 },
}

enum Report {
    Frame(Decoded),
    /// No more frames after these.
    End(u64),
    /// A key frame did not decode: nothing more will come.
    Failed(u64, String),
}

enum Codec {
    Vp8(Box<slop_media::vp8::Decoder>),
    Vp9(Box<slop_media::vp9::Decoder>),
    /// A decoder from outside `slop_media` (the system's H.264).
    External(Box<dyn slop_media::codec::VideoDecoder>),
}

impl Codec {
    fn new(kind: &VideoCodec) -> Result<Codec, String> {
        Ok(match kind {
            VideoCodec::Vp8 => match crate::sysdec::hw_vp8() {
                Some(hw) => Codec::External(hw),
                None => Codec::Vp8(Box::new(slop_media::vp8::Decoder::new())),
            },
            VideoCodec::Vp9 => match crate::sysdec::hw_vp9() {
                Some(hw) => Codec::External(hw),
                None => Codec::Vp9(Box::new(slop_media::vp9::Decoder::new())),
            },
            VideoCodec::H264(config) => Codec::External(crate::sysdec::video(config).map_err(|e| format!("h264: {e}"))?),
            VideoCodec::Av1 => Codec::External(crate::sysdec::av1().map_err(|e| format!("av1: {e}"))?),
            VideoCodec::Hevc(config) => Codec::External(crate::sysdec::hevc(config).map_err(|e| format!("hevc: {e}"))?),
        })
    }

    /// Decode one packet to the pictures that are ready, with their
    /// presentation times: one or none for VP8 and VP9, any number (of
    /// earlier packets too) for a decoder that reorders.
    fn decode_packet(&mut self, packet: &Packet) -> Result<Vec<(f64, VideoPicture)>, String> {
        match self {
            Codec::External(d) => {
                let sample = slop_media::codec::VideoSample { data: &packet.data, pts: packet.pts, dts: packet.dts.unwrap_or(packet.pts), keyframe: packet.keyframe };
                d.decode(sample)?.into_iter().map(external_picture).collect()
            }
            _ => Ok(self.decode(&packet.data)?.map(|pic| (packet.pts, pic)).into_iter().collect()),
        }
    }

    /// No more packets follow: the pictures a reordering decoder held back.
    fn finish(&mut self) -> Vec<(f64, VideoPicture)> {
        match self {
            Codec::External(d) => d.finish().into_iter().filter_map(|f| external_picture(f).ok()).collect(),
            _ => Vec::new(),
        }
    }

    /// Decode one packet; `Ok(None)` for a frame that is not shown.
    fn decode(&mut self, data: &[u8]) -> Result<Option<VideoPicture>, String> {
        match self {
            Codec::External(_) => Err("a reordering decoder takes whole packets".into()),
            Codec::Vp8(d) => match d.decode(data).map_err(|e| e.to_string())? {
                Some(f) if f.width <= MAX_SIDE && f.height <= MAX_SIDE => Ok(Some(VideoPicture::Yuv420(Arc::new(Yuv420Frame {
                    width: f.width as u32,
                    height: f.height as u32,
                    y: f.y.clone(),
                    u: f.u.clone(),
                    v: f.v.clone(),
                    y_stride: f.y_stride,
                    uv_stride: f.uv_stride,
                })))),
                Some(_) => Err("picture too large".into()),
                None => Ok(None),
            },
            Codec::Vp9(d) => match d.decode(data).map_err(|e| e.to_string())? {
                Some(f) => {
                    let (w, h) = (f.width as usize, f.height as usize);
                    if w > MAX_SIDE || h > MAX_SIDE {
                        return Err("picture too large".into());
                    }
                    let uv_stride = f.chroma_width() as usize;
                    Ok(Some(VideoPicture::Yuv420(Arc::new(Yuv420Frame {
                        width: f.width,
                        height: f.height,
                        y: f.y,
                        u: f.u,
                        v: f.v,
                        y_stride: w,
                        uv_stride,
                    }))))
                }
                None => Ok(None),
            },
        }
    }
}

/// A picture from an outside decoder as raw YUV 4:2:0 or NV12 planes, with its time.
fn external_picture(f: slop_media::codec::VideoFrame) -> Result<(f64, VideoPicture), String> {
    if f.width > MAX_SIDE || f.height > MAX_SIDE {
        return Err("picture too large".into());
    }
    let [p0, p1, p2] = f.planes;
    match f.format {
        slop_media::codec::VideoPixelFormat::Nv12 => Ok((
            f.pts,
            VideoPicture::Nv12(Arc::new(Nv12Frame {
                width: f.width as u32,
                height: f.height as u32,
                y: p0,
                uv: p1,
                y_stride: f.strides[0],
                uv_stride: f.strides[1],
            })),
        )),
        slop_media::codec::VideoPixelFormat::Yuv420p => Ok((
            f.pts,
            VideoPicture::Yuv420(Arc::new(Yuv420Frame {
                width: f.width as u32,
                height: f.height as u32,
                y: p0,
                u: p1,
                v: p2,
                y_stride: f.strides[0],
                uv_stride: f.strides[1],
            })),
        )),
    }
}

/// Wait up to [`POLL`] for a command while the store has nothing to read.
/// `Err` when the other side is gone.
fn idle(commands: &Receiver<Command>, pending: &mut Option<Command>) -> Result<(), ()> {
    match commands.recv_timeout(POLL) {
        Ok(c) => *pending = Some(c),
        Err(mpsc::RecvTimeoutError::Timeout) => {}
        Err(mpsc::RecvTimeoutError::Disconnected) => return Err(()),
    }
    Ok(())
}

/// The decoding thread's work: follow seek commands, decode, and send
/// frames while the queue has room. When the store runs out of frames
/// before its end (a `SourceBuffer` not yet appended to), it waits for more.
fn decode_loop(kind: VideoCodec, store: Arc<FrameStore>, commands: Receiver<Command>, out: SyncSender<Report>) {
    struct Job {
        generation: u64,
        start: Cursor,
        next: Cursor,
        show_from: Cursor,
        active_codec: VideoCodec,
        codec: Codec,
        /// A reordering codec: the frames of the group being decoded, in
        /// decode order.
        group: VecDeque<(Cursor, Packet)>,
        /// Pictures decoded and not yet sent.
        ready: VecDeque<(f64, VideoPicture)>,
        /// The decoder has been asked for what it held back.
        finished: bool,
    }
    /// Most frames read ahead for one group of a reordering codec.
    const GROUP_LIMIT: usize = 600;
    let mut job: Option<Job> = None;
    let mut pending: Option<Command> = None;
    loop {
        // The newest command wins; with nothing to do, wait for one.
        let mut command = pending.take();
        loop {
            let got = if job.is_none() && command.is_none() { commands.recv().map_err(|_| TryRecvError::Disconnected) } else { commands.try_recv() };
            match got {
                Ok(c) => command = Some(c),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        if let Some(Command::Seek { time, generation }) = command {
            let (start, target) = store.video_start(time).unwrap_or((Cursor::START, Cursor::START));
            let start_codec = store.video_codec_at(start).unwrap_or_else(|| kind.clone());
            job = match Codec::new(&start_codec) {
                Ok(codec) => Some(Job {
                    generation,
                    start,
                    next: start,
                    show_from: target,
                    active_codec: start_codec,
                    codec,
                    group: VecDeque::new(),
                    ready: VecDeque::new(),
                    finished: false,
                }),
                Err(e) => {
                    match deliver(&out, &commands, Report::Failed(generation, e)) {
                        Delivery::Sent => {}
                        Delivery::Interrupted(c) => pending = Some(c),
                        Delivery::Closed => return,
                    }
                    None
                }
            };
        }
        let Some(j) = job.as_mut() else { continue };
        // What is decoded goes out first.
        if let Some((pts, frame)) = j.ready.pop_front() {
            match deliver(&out, &commands, Report::Frame(Decoded { generation: j.generation, pts, frame })) {
                Delivery::Sent => {}
                Delivery::Interrupted(c) => pending = Some(c),
                Delivery::Closed => return,
            }
            continue;
        }
        // The next frame: of the group being decoded, or from the store. A
        // reordering codec's frames are read a group at a time (from a key
        // frame up to the next) and decoded in decode order.
        let next = match j.group.pop_front() {
            Some((at, packet)) => Next::Frame(at, packet),
            None if j.active_codec.reorders() => match store.group(j.next, GROUP_LIMIT) {
                Group::Frames(mut frames) => {
                    j.next = frames.last().map_or(j.next, |(at, _)| at.after());
                    frames.sort_by(|a, b| a.1.dts.unwrap_or(a.1.pts).total_cmp(&b.1.dts.unwrap_or(b.1.pts)));
                    j.group = frames.into();
                    continue;
                }
                Group::Wait => Next::Wait,
                Group::End => Next::End,
            },
            None => {
                let next = store.next(j.next);
                if let Next::Frame(at, _) = &next {
                    j.next = at.after();
                }
                next
            }
        };
        let (at, packet) = match next {
            Next::Frame(at, packet) => (at, packet),
            Next::Wait => {
                if video_log() {
                    eprintln!("video: {:9.3} s  waiting for data", video_log_time());
                }
                if idle(&commands, &mut pending).is_err() {
                    return;
                }
                continue;
            }
            Next::End => {
                if !j.finished {
                    j.finished = true;
                    let from = j.show_from.pts;
                    j.ready.extend(j.codec.finish().into_iter().filter(|(pts, _)| *pts + 1e-6 >= from));
                    continue;
                }
                let generation = j.generation;
                job = None;
                match deliver(&out, &commands, Report::End(generation)) {
                    Delivery::Sent => {}
                    Delivery::Interrupted(c) => pending = Some(c),
                    Delivery::Closed => return,
                }
                continue;
            }
        };
        // Mid-stream MSE init segment switch (e.g. adaptive H.264 480p -> 720p
        // or SourceBuffer.changeType()): drain the old decoder and open a fresh
        // one with this packet's codec/avcC at the exact packet boundary.
        if let Some(PacketCodec::Video(ref next_codec)) = packet.codec
            && *next_codec != j.active_codec
        {
            let from = j.show_from.pts;
            j.ready.extend(j.codec.finish().into_iter().filter(|(pts, _)| *pts + 1e-6 >= from));
            match Codec::new(next_codec) {
                Ok(codec) => {
                    if video_log() {
                        eprintln!("video: {:9.3} s  switched decoder at {:7.3}", video_log_time(), packet.pts);
                    }
                    j.codec = codec;
                    j.active_codec = next_codec.clone();
                }
                Err(e) => {
                    let generation = j.generation;
                    job = None;
                    match deliver(&out, &commands, Report::Failed(generation, e)) {
                        Delivery::Sent => {}
                        Delivery::Interrupted(c) => pending = Some(c),
                        Delivery::Closed => return,
                    }
                    continue;
                }
            }
        }
        let started = Instant::now();
        let decoded = j.codec.decode_packet(&packet);
        if video_log() {
            eprintln!("video: {:9.3} s  decoded {:7.3} in {:.1} ms", video_log_time(), packet.pts, started.elapsed().as_secs_f64() * 1000.0);
        }
        match decoded {
            // One picture per packet: shown from the target frame on. A
            // reordering decoder's pictures are told apart by their times.
            Ok(pictures) if !j.active_codec.reorders() => {
                if !at.cmp(&j.show_from).is_lt() {
                    j.ready.extend(pictures);
                }
            }
            Ok(pictures) => {
                let from = j.show_from.pts;
                j.ready.extend(pictures.into_iter().filter(|(pts, _)| *pts + 1e-6 >= from));
            }
            // The frame decoding starts from does not decode: nothing to
            // show. Any other frame that does not decode just keeps the
            // last picture.
            Err(e) if at == j.start => {
                let generation = j.generation;
                job = None;
                match deliver(&out, &commands, Report::Failed(generation, e)) {
                    Delivery::Sent => {}
                    Delivery::Interrupted(c) => pending = Some(c),
                    Delivery::Closed => return,
                }
            }
            Err(_) => {}
        }
    }
}

enum Delivery {
    Sent,
    /// A command came while the queue was full: the report is dropped.
    Interrupted(Command),
    Closed,
}

/// Send `report`, waiting while the queue is full but listening for commands.
fn deliver(out: &SyncSender<Report>, commands: &Receiver<Command>, mut report: Report) -> Delivery {
    loop {
        match out.try_send(report) {
            Ok(()) => return Delivery::Sent,
            Err(TrySendError::Disconnected(_)) => return Delivery::Closed,
            Err(TrySendError::Full(r)) => report = r,
        }
        match commands.recv_timeout(Duration::from_millis(5)) {
            Ok(c) => return Delivery::Interrupted(c),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Delivery::Closed,
        }
    }
}

/// The presentation side of a video track: a decoding thread and the next
/// frame it has ready. Dropping the player ends the thread.
pub struct Player {
    commands: Sender<Command>,
    reports: Receiver<Report>,
    generation: u64,
    next: Option<Decoded>,
    /// The decoder has sent every frame of the current generation.
    pub end_of_stream: bool,
    pub failed: Option<String>,
    /// Frames that came due (shown or skipped), and those skipped because a
    /// later one was already due: `getVideoPlaybackQuality()`. Players lower
    /// their quality when frames are dropped.
    pub total_frames: u64,
    pub dropped_frames: u64,
}

impl Player {
    /// A player for the frames of `store`, idle until the first seek.
    pub fn new(codec: VideoCodec, store: Arc<FrameStore>) -> Player {
        let (commands, command_rx) = mpsc::channel();
        let (report_tx, reports) = mpsc::sync_channel(QUEUE_FRAMES);
        // If the thread cannot start, the player just never gets frames.
        let _ = std::thread::Builder::new().name("video decode".into()).spawn(move || decode_loop(codec, store, command_rx, report_tx));
        Player { commands, reports, generation: 0, next: None, end_of_stream: false, failed: None, total_frames: 0, dropped_frames: 0 }
    }

    /// Show the frame at `time` next, dropping what is queued.
    pub fn seek(&mut self, time: f64) {
        self.generation += 1;
        self.next = None;
        self.end_of_stream = false;
        let _ = self.commands.send(Command::Seek { time, generation: self.generation });
    }

    fn fill(&mut self) {
        while self.next.is_none() {
            match self.reports.try_recv() {
                Ok(Report::Frame(f)) if f.generation == self.generation => self.next = Some(f),
                Ok(Report::End(g)) if g == self.generation => self.end_of_stream = true,
                Ok(Report::Failed(g, e)) if g == self.generation => self.failed = Some(e),
                Ok(_) => {}
                Err(_) => break,
            }
        }
    }

    /// The newest frame due at media time `time`, if one is ready; older
    /// due frames are skipped (dropped frames, when decoding falls behind).
    /// With `first`, the next frame is taken even if it is not due yet:
    /// after a seek, the picture should change as soon as it can.
    pub fn poll(&mut self, time: f64, first: bool) -> Option<Decoded> {
        let mut shown = None;
        loop {
            self.fill();
            match &self.next {
                Some(f) if f.pts <= time + 1e-6 || (first && shown.is_none()) => {
                    self.total_frames += 1;
                    if shown.is_some() {
                        self.dropped_frames += 1;
                    }
                    shown = self.next.take();
                }
                _ => return shown,
            }
        }
    }

    /// When the next frame is due (media time), if one is ready.
    pub fn next_due(&self) -> Option<f64> {
        self.next.as_ref().map(|f| f.pts)
    }

    /// Whether the decoder has nothing ready yet.
    pub fn starved(&self) -> bool {
        self.next.is_none() && !self.end_of_stream && self.failed.is_none()
    }
}

// ----- Sound --------------------------------------------------------------------------------

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `SLOP_DEBUG_AUDIO` is set: log audio output activity on stderr.
fn audio_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SLOP_DEBUG_AUDIO").is_some_and(|v| !v.is_empty() && v != "0"))
}

enum AudioDecoder {
    Opus { decoder: Box<slop_media::opus::MultistreamDecoder>, gain: f32 },
    Vorbis(Box<slop_media::vorbis::Decoder>),
    /// A decoder from outside `slop_media` (the system's AAC).
    External(Box<dyn slop_media::codec::AudioDecoder>),
}

impl AudioDecoder {
    fn new(codec: &AudioCodec) -> Result<AudioDecoder, String> {
        Ok(match codec {
            AudioCodec::Opus(head) => AudioDecoder::Opus {
                decoder: Box::new(slop_media::opus::MultistreamDecoder::new(head).map_err(|e| format!("opus: {e:?}"))?),
                gain: head.gain_factor(),
            },
            AudioCodec::Vorbis(h) => AudioDecoder::Vorbis(Box::new(slop_media::vorbis::Decoder::new(&h[0], &h[1], &h[2]).map_err(|e| format!("vorbis: {e:?}"))?)),
            AudioCodec::Aac(config) => AudioDecoder::External(crate::sysdec::audio(config).map_err(|e| format!("aac: {e}"))?),
        })
    }

    /// Interleaved samples in WAVE channel order. A packet that does not
    /// decode is silence as long as it would have lasted (Opus), or nothing
    /// (Vorbis, whose decoder state is left unchanged by an error).
    fn decode(&mut self, data: &[u8], channels: usize) -> Vec<f32> {
        match self {
            AudioDecoder::Opus { decoder, gain } => match decoder.decode_float(data) {
                Ok(mut pcm) => {
                    if *gain != 1.0 {
                        pcm.iter_mut().for_each(|s| *s *= *gain);
                    }
                    reorder_channels(&mut pcm, channels);
                    pcm
                }
                Err(_) => vec![0.0; slop_media::opus::packet_samples(data).unwrap_or(0).min(5760) * channels],
            },
            AudioDecoder::Vorbis(d) => {
                let mut pcm = d.decode(data).unwrap_or_default();
                reorder_channels(&mut pcm, channels);
                pcm
            }
            // Already in WAVE order.
            AudioDecoder::External(d) => d.decode(data).unwrap_or_default(),
        }
    }
}

/// Decode a whole audio track to interleaved samples in WAVE channel order,
/// from time 0 (the codec delay dropped) to its end (padding dropped), for
/// `decodeAudioData` (webaudio/decode.rs).
pub fn decode_track(track: &AudioTrack) -> Result<Vec<f32>, String> {
    let channels = usize::from(track.channels.max(1));
    let rate = f64::from(track.rate.max(1));
    let mut decoder = AudioDecoder::new(&track.codec)?;
    let mut out = Vec::new();
    for packet in &track.packets {
        let mut pcm = decoder.decode(&packet.data, channels);
        if packet.discard > 0.0 {
            let keep = (pcm.len() / channels).saturating_sub((packet.discard * rate).round() as usize);
            pcm.truncate(keep * channels);
        }
        if packet.pts < 0.0 {
            let skip = ((-packet.pts * rate).round() as usize).min(pcm.len() / channels);
            pcm.drain(..skip * channels);
        }
        out.extend_from_slice(&pcm);
    }
    Ok(out)
}

/// The audio decoding thread: decode from where a seek command says
/// ([`FrameStore::audio_start`]), drop the samples before its target, pass
/// the rest through the speed change in `map` and push the result into
/// `sink` while it holds less than [`AUDIO_QUEUE_SECONDS`]. `gate` holds
/// the generation the output was last flushed for: samples of an older one
/// are never pushed (nor fed to `map`, which the flush restarted). When the
/// store runs out before its end, it waits for more (the output underruns,
/// which stops the clock).
fn audio_loop(
    track: AudioInfo,
    store: Arc<FrameStore>,
    sink: AudioSink,
    gate: Arc<Mutex<u64>>,
    map: Arc<Mutex<RateMap>>,
    commands: Receiver<(f64, u64)>,
    pushed: Arc<AtomicU64>,
) {
    struct Job {
        generation: u64,
        target: f64,
        next: Cursor,
        /// Media time of the next sample decoded, once known.
        time: Option<f64>,
        /// Samples have been pushed for this job.
        started: bool,
        active_aac: Option<Arc<Vec<u8>>>,
        decoder: AudioDecoder,
    }
    let channels = usize::from(track.channels.max(1));
    let rate = f64::from(track.rate.max(1));
    let mut job: Option<Job> = None;
    let mut pending: Option<(f64, u64)> = None;
    let mut logged_seconds = 0u64;
    loop {
        // The newest command wins; with nothing to do, wait for one.
        let mut command = pending.take();
        loop {
            let got = if job.is_none() && command.is_none() { commands.recv().map_err(|_| TryRecvError::Disconnected) } else { commands.try_recv() };
            match got {
                Ok(c) => command = Some(c),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        if let Some((target, generation)) = command {
            let next = store.audio_start(target, track.pre_roll);
            let start_aac = store.aac_config_at(next).or_else(|| match &track.codec {
                AudioCodec::Aac(cfg) => Some(cfg.clone()),
                _ => None,
            });
            let opened = match &start_aac {
                Some(cfg) => AudioDecoder::new(&AudioCodec::Aac(cfg.clone())),
                None => AudioDecoder::new(&track.codec),
            };
            match opened {
                Ok(decoder) => job = Some(Job { generation, target, next, time: None, started: false, active_aac: start_aac, decoder }),
                Err(e) => {
                    if audio_log() {
                        eprintln!("audio: decoder failed to start: {e}");
                    }
                    job = None;
                    continue;
                }
            }
        }
        let Some(j) = job.as_mut() else { continue };
        // Back-pressure: wait while enough is queued, listening for commands.
        if sink.queued_seconds() >= AUDIO_QUEUE_SECONDS {
            match commands.recv_timeout(Duration::from_millis(20)) {
                Ok(c) => pending = Some(c),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
            continue;
        }
        let packet = match store.next(j.next) {
            Next::Frame(at, packet) => {
                j.next = at.after();
                packet
            }
            Next::Wait => {
                match commands.recv_timeout(POLL) {
                    Ok(c) => pending = Some(c),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
                continue;
            }
            Next::End => {
                let g = lock(&gate);
                if *g == j.generation {
                    // The rest of what the speed change holds back.
                    let mut tail = Vec::new();
                    lock(&map).speed.finish_into(&mut tail);
                    if !tail.is_empty() {
                        sink.push(&tail);
                        pushed.fetch_add((tail.len() / channels) as u64, Ordering::Relaxed);
                    }
                    sink.end_of_stream();
                    if audio_log() {
                        eprintln!("audio: end of stream after {} frames pushed", pushed.load(Ordering::Relaxed));
                    }
                }
                drop(g);
                job = None;
                continue;
            }
        };
        if let Some(PacketCodec::Aac(ref cfg)) = packet.codec
            && j.active_aac.as_ref() != Some(cfg)
            && let Ok(decoder) = AudioDecoder::new(&AudioCodec::Aac(cfg.clone()))
        {
            j.decoder = decoder;
            j.active_aac = Some(cfg.clone());
        }
        let mut pcm = j.decoder.decode(&packet.data, channels);
        if packet.discard > 0.0 {
            let keep = (pcm.len() / channels).saturating_sub((packet.discard * rate).round() as usize);
            pcm.truncate(keep * channels);
        }
        let frames = pcm.len() / channels;
        if frames == 0 {
            continue;
        }
        let start = match j.time {
            None => packet.pts,
            Some(expected) if packet.pts > expected + 0.04 => {
                // Resync across a timestamp gap (e.g. HLS segment boundary or
                // disjoint MSE ranges) instead of letting `j.time` drift behind
                // `packet.pts` and drop or desync subsequent audio.
                if j.started {
                    let gap = (((packet.pts - expected) * rate).round().max(0.0) as usize).min(rate as usize * 2);
                    if gap > 0 {
                        pcm.splice(0..0, std::iter::repeat_n(0.0, gap * channels));
                    }
                }
                packet.pts
            }
            Some(expected) => expected,
        };
        j.time = Some(start + frames as f64 / rate);
        // Drop what lies before the target (pre-roll, Opus pre-skip).
        let skip = (((j.target - start) * rate).round().max(0.0) as usize).min(frames);
        pcm.drain(..skip * channels);
        if pcm.is_empty() {
            continue;
        }
        if !j.started {
            j.started = true;
            // The output was flushed at the target: a gap before the first
            // sample (a file whose sound starts late) is silence.
            let gap = (((start - j.target) * rate).round().max(0.0) as usize).min(rate as usize * 10);
            if gap > 0 {
                pcm.splice(0..0, std::iter::repeat_n(0.0, gap * channels));
            }
        }
        let g = lock(&gate);
        if *g != j.generation {
            // A seek is on its way: this job is stale.
            drop(g);
            job = None;
            continue;
        }
        let mut out = Vec::new();
        lock(&map).speed.push_into(&pcm, &mut out);
        sink.push(&out);
        drop(g);
        let total = pushed.fetch_add((out.len() / channels) as u64, Ordering::Relaxed) + (out.len() / channels) as u64;
        if audio_log() && total / track.rate as u64 > logged_seconds {
            logged_seconds = total / track.rate as u64;
            let peak = out.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
            eprintln!("audio: {total} frames pushed ({:.2} s of media, {:.2} s queued, peak={peak:.3})", j.time.unwrap_or(0.0), sink.queued_seconds());
        }
    }
}

/// How the decoded sound is sped up or slowed down for `playbackRate`,
/// between the decoder and the output (frames at the track's rate in and
/// out, interleaved).
///
/// Every seek and every rate change flushes the output and restarts this
/// (see [`Sound::flush`]), so one `Speed` only ever runs at one rate:
/// output frame `n` since the flush plays input frame
/// [`Speed::input_position_at`]`(n)`.
pub enum Speed {
    /// Rate exactly 1: the samples pass unchanged. The stretcher would be
    /// an exact pass-through too, but with about 35 ms of latency; since
    /// every rate change restarts the speed change, bypassing it here is
    /// safe (a stretcher put back in is always fresh or reset).
    Direct,
    /// WSOLA time stretching: the speed changes, the pitch does not
    /// (`preservesPitch` true, the default).
    Stretch(Box<TimeStretcher>),
    /// Resampling from `rate × hz` to `hz`: speed and pitch change together
    /// (`preservesPitch` false), like a tape played faster. `ratio` is the
    /// exact input frames per output frame (the source rate rounded to 1 Hz).
    Resample { resampler: Box<Resampler>, ratio: f64, frame: Vec<f32> },
}

impl Speed {
    /// A speed change for `rate` (clamped to the audible range) on audio
    /// at `hz` with `channels` channels.
    pub fn new(hz: u32, channels: usize, rate: f64, preserves_pitch: bool) -> Speed {
        let rate = if rate.is_finite() { rate.clamp(MIN_AUDIBLE_RATE, MAX_AUDIBLE_RATE) } else { 1.0 };
        let hz = hz.max(1);
        if rate == 1.0 {
            Speed::Direct
        } else if preserves_pitch {
            let mut ts = TimeStretcher::new(hz, channels);
            ts.set_rate(rate);
            Speed::Stretch(Box::new(ts))
        } else {
            let in_hz = (f64::from(hz) * rate).round().max(1.0) as u32;
            Speed::Resample {
                resampler: Box::new(Resampler::new(in_hz, hz, channels)),
                ratio: f64::from(in_hz) / f64::from(hz),
                frame: vec![0.0; channels.max(1)],
            }
        }
    }

    /// Start again (a seek, or a new rate): a WSOLA stretcher staying at a
    /// stretching rate is [`reset`](TimeStretcher::reset) and kept (its
    /// buffers reused), anything else is built anew.
    fn restart(&mut self, hz: u32, channels: usize, rate: f64, preserves_pitch: bool) {
        let next = Speed::new(hz, channels, rate, preserves_pitch);
        match (&mut *self, &next) {
            (Speed::Stretch(ts), Speed::Stretch(n)) if ts.channels() == n.channels() => {
                ts.reset();
                ts.set_rate(n.rate());
            }
            _ => *self = next,
        }
    }

    /// Pass `pcm` through, appending what is ready to `out`.
    pub fn push_into(&mut self, pcm: &[f32], out: &mut Vec<f32>) {
        match self {
            Speed::Direct => out.extend_from_slice(pcm),
            Speed::Stretch(ts) => ts.push_into(pcm, out),
            Speed::Resample { resampler, frame, .. } => {
                resampler.push(pcm);
                while resampler.next_frame(frame) {
                    out.extend_from_slice(frame);
                }
            }
        }
    }

    /// End of stream: append the rest, keeping the time map.
    pub fn finish_into(&mut self, out: &mut Vec<f32>) {
        match self {
            Speed::Direct => {}
            Speed::Stretch(ts) => ts.finish_into(out),
            Speed::Resample { resampler, frame, .. } => {
                resampler.flush_tail();
                while resampler.next_frame(frame) {
                    out.extend_from_slice(frame);
                }
            }
        }
    }

    /// The input frame (fractional, since the last restart) that output
    /// frame `out` plays.
    pub fn input_position_at(&self, out: f64) -> f64 {
        let out = out.max(0.0);
        match self {
            Speed::Direct => out,
            Speed::Stretch(ts) => {
                let whole = out.floor();
                ts.input_position_at(whole as u64) + (out - whole) * ts.rate()
            }
            Speed::Resample { ratio, .. } => out * ratio,
        }
    }
}

/// The map from what the audio output has played to media time, shared by
/// the decoding thread (which feeds `speed`) and the media clock. The
/// output is flushed to frame 0 at every seek or rate change, so the frame
/// being heard, `n`, is media time `start + speed.input_position_at(n) / hz`.
pub struct RateMap {
    /// Media time of output frame 0: the last seek, or where the rate last
    /// changed.
    start: f64,
    speed: Speed,
}

/// How an element opens its audio output: the device (or a real-time null
/// sink when there is none), or something else in tests.
pub type AudioOpener = fn(rate: u32, channels: u16) -> Result<AudioOutput, AudioError>;

/// Play without sound (a real-time null sink keeps the clock): `--watch`,
/// or `SLOP_NO_AUDIO`.
pub static SILENT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn default_opener(rate: u32, channels: u16) -> Result<AudioOutput, AudioError> {
    if cfg!(test) || SILENT.load(std::sync::atomic::Ordering::Relaxed) || std::env::var_os("SLOP_NO_AUDIO").is_some() {
        // Unit tests keep quiet and do not depend on a sound card.
        AudioOutput::open_null(rate, channels, 48_000, crate::audio::NullClock::RealTime)
    } else {
        AudioOutput::open_or_null(rate, channels)
    }
}

/// The sound of one element: its audio output and the thread decoding into
/// it. Dropping it stops both.
pub struct Sound {
    output: Arc<AudioOutput>,
    commands: Sender<(f64, u64)>,
    gate: Arc<Mutex<u64>>,
    map: Arc<Mutex<RateMap>>,
    generation: u64,
    /// The track's sample rate.
    hz: u32,
    channels: usize,
    /// The playback rate and pitch mode the next seek or flush applies.
    rate: f64,
    preserves_pitch: bool,
    /// Frames pushed to the output so far (all generations; after the
    /// speed change), for tests.
    #[cfg_attr(not(test), allow(dead_code))]
    pushed: Arc<AtomicU64>,
}

impl Sound {
    /// Open an output for a track and a thread to decode `store` into it,
    /// idle until the first seek.
    pub fn open(track: AudioInfo, store: Arc<FrameStore>, open: AudioOpener) -> Result<Sound, String> {
        let output = open(track.rate, track.channels).map_err(|e| e.to_string())?;
        if audio_log() {
            let d = output.device();
            let codec = match track.codec {
                AudioCodec::Opus(_) => "opus",
                AudioCodec::Vorbis(_) => "vorbis",
                AudioCodec::Aac(_) => "aac",
            };
            eprintln!(
                "audio: opened {} output, device {} Hz {} ch {}, for {codec} {} Hz {} ch ({} packets)",
                d.backend,
                d.rate,
                d.channels,
                d.sample_format,
                track.rate,
                track.channels,
                store.len()
            );
        }
        let (commands, command_rx) = mpsc::channel();
        let gate = Arc::new(Mutex::new(0));
        let pushed = Arc::new(AtomicU64::new(0));
        let (hz, channels) = (track.rate.max(1), usize::from(track.channels.max(1)));
        let map = Arc::new(Mutex::new(RateMap { start: 0.0, speed: Speed::Direct }));
        let (sink, g, m, p) = (output.sink(), gate.clone(), map.clone(), pushed.clone());
        std::thread::Builder::new()
            .name("audio decode".into())
            .spawn(move || audio_loop(track, store, sink, g, m, command_rx, p))
            .map_err(|e| e.to_string())?;
        Ok(Sound { output: Arc::new(output), commands, gate, map, generation: 0, hz, channels, rate: 1.0, preserves_pitch: true, pushed })
    }

    /// Open an output for a track and start decoding `store` at `time`,
    /// at playback rate `rate`.
    pub fn start(track: AudioInfo, store: Arc<FrameStore>, time: f64, rate: f64, preserves_pitch: bool, open: AudioOpener) -> Result<Sound, String> {
        let mut sound = Sound::open(track, store, open)?;
        sound.set_speed(rate, preserves_pitch);
        sound.seek(time);
        Ok(sound)
    }

    /// The playback rate (clamped to the audible range) and pitch mode
    /// from the next [`Sound::seek`] or [`Sound::flush`] on.
    pub fn set_speed(&mut self, rate: f64, preserves_pitch: bool) {
        self.rate = rate;
        self.preserves_pitch = preserves_pitch;
    }

    /// Drop what is queued and decode from `time` on.
    pub fn seek(&mut self, time: f64) {
        self.flush(time);
        let _ = self.commands.send((time.max(0.0), self.generation));
    }

    /// Drop what is queued and stop decoding, the output standing at
    /// `time` (until the next seek). The output's frames count from 0 again
    /// and the speed change restarts at the current rate, so the clock
    /// reads `time` until new sound is heard. Under the gate lock, so no
    /// samples of the old generation reach the new speed change.
    pub fn flush(&mut self, time: f64) {
        let mut g = lock(&self.gate);
        self.generation += 1;
        *g = self.generation;
        let mut map = lock(&self.map);
        map.start = time.max(0.0);
        map.speed.restart(self.hz, self.channels, self.rate, self.preserves_pitch);
        self.output.flush(0.0);
    }

    #[cfg(test)]
    pub fn output(&self) -> &AudioOutput {
        &self.output
    }

    /// The clock source for [`MediaClock::set_master`].
    fn clock(&self) -> Box<dyn ClockSource> {
        Box::new(SoundClock { output: self.output.clone(), map: self.map.clone(), hz: f64::from(self.hz) })
    }
}

/// The audio output as the media clock: the position as heard, mapped back
/// through the speed change, until the stream has played out.
struct SoundClock {
    output: Arc<AudioOutput>,
    map: Arc<Mutex<RateMap>>,
    hz: f64,
}

impl ClockSource for SoundClock {
    fn position(&self) -> Option<f64> {
        if self.output.is_drained() {
            return None;
        }
        let heard = self.output.position_frames();
        let map = lock(&self.map);
        Some(map.start + map.speed.input_position_at(heard) / self.hz)
    }
}

// ----- The media clock ------------------------------------------------------------------------

/// Something that knows the media position better than the wall clock:
/// the audio output. It returns the media time of the sample being heard
/// now, or `None` while it cannot tell (its stream has played out), and
/// the clock then runs on the wall clock from the last position it gave.
pub trait ClockSource: Send {
    fn position(&self) -> Option<f64>;
}

/// The position on the media timeline (the "current playback position",
/// 4.8.11.6). Runs at `rate` from where it was started while running, or
/// follows its master.
pub struct MediaClock {
    position: f64,
    since: Option<Instant>,
    rate: f64,
    master: Option<Box<dyn ClockSource>>,
    /// The last position known while running and when: the wall clock
    /// carries on from here when the master stops knowing.
    anchor: Cell<Option<(f64, Instant)>>,
}

impl Default for MediaClock {
    fn default() -> Self {
        MediaClock { position: 0.0, since: None, rate: 1.0, master: None, anchor: Cell::new(None) }
    }
}

impl MediaClock {
    /// The position at `at`.
    pub fn now(&self, at: Instant) -> f64 {
        let Some(since) = self.since else { return self.position };
        if let Some(p) = self.master.as_ref().and_then(|m| m.position()) {
            self.anchor.set(Some((p, at)));
            return p;
        }
        let (from, t) = self.anchor.get().unwrap_or((self.position, since));
        from + at.saturating_duration_since(t).as_secs_f64() * self.rate
    }

    pub fn running(&self) -> bool {
        self.since.is_some()
    }

    pub fn start(&mut self, at: Instant) {
        if self.since.is_none() {
            self.since = Some(at);
            self.anchor.set(Some((self.position, at)));
        }
    }

    pub fn stop(&mut self, at: Instant) {
        self.position = self.now(at);
        self.since = None;
        self.anchor.set(None);
    }

    /// Jump to `position`, running on from there if running.
    pub fn set(&mut self, position: f64, at: Instant) {
        self.position = position;
        if self.since.is_some() {
            self.since = Some(at);
            self.anchor.set(Some((position, at)));
        }
    }

    pub fn set_rate(&mut self, rate: f64, at: Instant) {
        let position = self.now(at);
        self.set(position, at);
        self.rate = rate;
    }

    /// Let `source` drive the clock while it knows the position.
    pub fn set_master(&mut self, source: Option<Box<dyn ClockSource>>, at: Instant) {
        let position = self.now(at);
        self.master = source;
        self.set(position, at);
    }
}

/// A [`MediaClock`] shared by the script thread, which starts, stops and
/// seeks it and reads `currentTime` from it, and the element's video
/// [`Presenter`], which reads it to know which frame is due.
#[derive(Clone, Default)]
pub struct SharedClock(Arc<Mutex<MediaClock>>);

impl SharedClock {
    pub fn now(&self, at: Instant) -> f64 {
        lock(&self.0).now(at)
    }

    pub fn running(&self) -> bool {
        lock(&self.0).running()
    }

    /// The rate the clock runs at (on the wall clock; a master runs at
    /// about the same rate).
    pub fn rate(&self) -> f64 {
        lock(&self.0).rate
    }

    pub fn start(&self, at: Instant) {
        lock(&self.0).start(at);
    }

    pub fn stop(&self, at: Instant) {
        lock(&self.0).stop(at);
    }

    pub fn set(&self, position: f64, at: Instant) {
        lock(&self.0).set(position, at);
    }

    pub fn set_rate(&self, rate: f64, at: Instant) {
        lock(&self.0).set_rate(rate, at);
    }

    pub fn set_master(&self, source: Option<Box<dyn ClockSource>>, at: Instant) {
        lock(&self.0).set_master(source, at);
    }
}

// ----- Presentation -------------------------------------------------------------------------

/// Where a video's frames go as they come due: the window, which shows
/// each as the picture of the element's node. Called on the presenter's
/// thread (or the script thread), so it must only hand the picture over.
/// None retires the last presented picture when the element loads
/// another resource. It travels through the same ordered slot as frames.
pub type FrameSink = Arc<dyn Fn(Option<VideoPicture>) + Send + Sync>;

/// `SLOP_DEBUG_VIDEO` is set: log frame deliveries on stderr.
pub fn video_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SLOP_DEBUG_VIDEO").is_some_and(|v| !v.is_empty() && v != "0"))
}

/// Seconds since the first video log line, for timestamps.
pub fn video_log_time() -> f64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// How long the presenter sleeps when no frame is coming (it is woken
/// when the clock starts, stops or jumps).
const PRESENT_IDLE: Duration = Duration::from_millis(50);
/// How often it looks while the decoder has nothing ready.
const PRESENT_POLL: Duration = Duration::from_millis(4);

/// Which frame of a video shows when (the compositor's side of a video
/// element): the [`Player`] decoding it, the clock it follows, and the
/// frame shown now. Once the element has a [`FrameSink`] it runs on a
/// thread of its own ([`Video`]), so frames keep coming at their times
/// while the page's scripts are busy; the script thread still polls it on
/// its ticks, for the element's state (seeks, readyState, the end).
struct Presenter {
    player: Player,
    clock: SharedClock,
    /// After a seek: take the next frame even if it is not due yet.
    awaiting: bool,
    /// While an MSE seek waits for the target position to be buffered: do not
    /// consume or display stale frames from the previous buffered range.
    holding: bool,
    /// A frame came while awaiting: the script thread finishes the seek.
    arrived: bool,
    frame: Option<VideoPicture>,
    /// Frames shown so far, so the script thread notices new ones.
    shown: u64,
    sink: Option<FrameSink>,
    /// What the controls show, as the script thread last saw it.
    controls: bool,
    paused: bool,
    duration: f64,
}

impl Presenter {
    /// Show the frame at `time` next (decoding restarts there).
    fn seek(&mut self, time: f64) {
        self.player.seek(time);
        self.holding = false;
        self.awaiting = true;
        self.arrived = false;
    }

    /// Take the frame due now from the decoder, if one is, and hand it to the sink.
    fn present(&mut self, now: Instant) {
        if self.holding {
            return;
        }
        let position = self.clock.now(now);
        let Some(f) = self.player.poll(position, self.awaiting) else { return };
        if self.awaiting {
            self.awaiting = false;
            self.arrived = true;
        }
        if video_log() {
            let thread = std::thread::current();
            eprintln!("video: {:9.3} s  frame {:7.3} at {:7.3} ({})", video_log_time(), f.pts, position, thread.name().unwrap_or("?"));
        }
        self.frame = Some(f.frame);
        self.shown += 1;
        self.deliver(now);
    }

    /// The video frame ready for presentation: raw YUV 4:2:0 when no browser
    /// controls overlay is drawn over it (so the GPU path avoids CPU colour
    /// conversion completely), or RGBA with controls drawn on top.
    fn video_picture(&self, now: Instant) -> Option<VideoPicture> {
        let frame = self.frame.as_ref()?;
        if !self.controls {
            return Some(frame.clone());
        }
        let mut image = frame.to_image();
        let d = self.duration;
        let progress = if d.is_finite() && d > 0.0 { (self.clock.now(now).clamp(0.0, d) / d) as f32 } else { 0.0 };
        draw_controls(&mut image, self.paused, progress);
        Some(VideoPicture::Rgba(image))
    }

    /// The picture as RGBA (used by `take_frame` for headless/CLI/tests).
    fn picture(&self, now: Instant) -> Option<Image> {
        self.video_picture(now).map(|p| p.to_image())
    }

    /// Hand the picture to the sink, if there is one.
    fn deliver(&self, now: Instant) {
        if let Some(sink) = &self.sink
            && let Some(picture) = self.video_picture(now)
        {
            sink(Some(picture));
        }
    }

    /// How long the presenter's thread may sleep: until the next frame is
    /// due, or a short while when it waits for the decoder.
    fn wait(&self, now: Instant) -> Duration {
        let p = &self.player;
        if self.holding || p.failed.is_some() || (self.awaiting && p.end_of_stream) {
            return PRESENT_IDLE;
        }
        if self.awaiting {
            return PRESENT_POLL;
        }
        if !self.clock.running() {
            return PRESENT_IDLE;
        }
        match p.next_due() {
            Some(due) => {
                let ahead = (due - self.clock.now(now)) / self.clock.rate().max(1e-3);
                // Woken at least every PRESENT_IDLE: an audio clock drifts from the wall clock.
                Duration::from_secs_f64(ahead.clamp(0.001, PRESENT_IDLE.as_secs_f64()))
            }
            None if p.end_of_stream => PRESENT_IDLE,
            None => PRESENT_POLL,
        }
    }
}

/// An element's video: its [`Presenter`], and once frames have a sink, the
/// thread that presents them. Dropping it ends the thread.
struct Video {
    presenter: Arc<Mutex<Presenter>>,
    /// Wakes the presenter's thread, once there is one.
    wake: Option<Sender<()>>,
}

impl Video {
    fn new(player: Player, clock: SharedClock, sink: Option<FrameSink>) -> Video {
        let presenter = Presenter { player, clock, awaiting: false, holding: false, arrived: false, frame: None, shown: 0, sink: None, controls: false, paused: true, duration: f64::NAN };
        let mut video = Video { presenter: Arc::new(Mutex::new(presenter)), wake: None };
        if let Some(sink) = sink {
            video.set_sink(sink);
        }
        video
    }

    fn lock(&self) -> MutexGuard<'_, Presenter> {
        lock(&self.presenter)
    }

    /// The clock started, stopped or jumped, or a seek began: look again now.
    fn nudge(&self) {
        if let Some(wake) = &self.wake {
            let _ = wake.send(());
        }
    }

    /// The presenter runs on its own thread, handing frames to a sink.
    fn threaded(&self) -> bool {
        self.wake.is_some()
    }

    /// Send frames to `sink` from now on (the current one at once), from a
    /// thread of their own.
    fn set_sink(&mut self, sink: FrameSink) {
        {
            let mut p = self.lock();
            p.sink = Some(sink);
            p.deliver(Instant::now());
        }
        if self.wake.is_none() {
            let (wake, woken) = mpsc::channel();
            let presenter = self.presenter.clone();
            if video_log() {
                eprintln!("video: {:9.3} s  presenter thread starts", video_log_time());
            }
            match std::thread::Builder::new().name("video present".into()).spawn(move || present_loop(presenter, woken)) {
                Ok(_) => self.wake = Some(wake),
                // Without the thread, the script thread's ticks present.
                Err(_) => self.lock().sink = None,
            }
        }
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        // No frame of this video reaches the window after this; dropping
        // `wake` then ends the thread.
        self.lock().sink = None;
    }
}

/// The presenter's thread: show each frame when the clock reaches it.
fn present_loop(presenter: Arc<Mutex<Presenter>>, woken: Receiver<()>) {
    loop {
        let wait = {
            let mut p = lock(&presenter);
            if p.sink.is_none() {
                return;
            }
            let now = Instant::now();
            p.present(now);
            p.wait(now)
        };
        match woken.recv_timeout(wait) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

// ----- Autoplay policy ----------------------------------------------------------------------

/// Browser-wide autoplay policy for `<video autoplay>` / `<audio autoplay>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum AutoplayPolicy {
    /// Block autoplay with sound; muted media may still autoplay (default).
    BlockUnmuted = 0,
    /// Block all autoplay, even when muted.
    BlockAll = 1,
    /// Allow all autoplay.
    Allow = 2,
}

impl AutoplayPolicy {
    pub const ALL: [AutoplayPolicy; 3] = [AutoplayPolicy::BlockUnmuted, AutoplayPolicy::BlockAll, AutoplayPolicy::Allow];

    pub fn key(self) -> &'static str {
        match self {
            AutoplayPolicy::BlockUnmuted => "block-unmuted",
            AutoplayPolicy::BlockAll => "block-all",
            AutoplayPolicy::Allow => "allow",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            AutoplayPolicy::BlockUnmuted => "Blockera med ljud (rekommenderas)",
            AutoplayPolicy::BlockAll => "Blockera all automatisk uppspelning",
            AutoplayPolicy::Allow => "Tillåt alltid",
        }
    }

    pub fn from_key(key: &str) -> Option<AutoplayPolicy> {
        AutoplayPolicy::ALL.into_iter().find(|p| p.key() == key)
    }

    fn from_u8(v: u8) -> AutoplayPolicy {
        match v {
            1 => AutoplayPolicy::BlockAll,
            2 => AutoplayPolicy::Allow,
            _ => AutoplayPolicy::BlockUnmuted,
        }
    }
}

static AUTOPLAY_POLICY: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(AutoplayPolicy::BlockUnmuted as u8);

pub fn set_autoplay_policy(policy: AutoplayPolicy) {
    AUTOPLAY_POLICY.store(policy as u8, std::sync::atomic::Ordering::Relaxed);
}

pub fn autoplay_policy() -> AutoplayPolicy {
    AutoplayPolicy::from_u8(AUTOPLAY_POLICY.load(std::sync::atomic::Ordering::Relaxed))
}

/// Whether autoplay is allowed under the current policy for an element with
/// effective `muted` state and `volume`.
pub fn autoplay_allowed(muted: bool, volume: f64) -> bool {
    match autoplay_policy() {
        AutoplayPolicy::Allow => true,
        AutoplayPolicy::BlockUnmuted => muted || volume <= 0.0,
        AutoplayPolicy::BlockAll => false,
    }
}

// ----- The element --------------------------------------------------------------------------

/// What the element's content attributes say, read when it is ticked.
#[derive(Clone, Copy, Default)]
pub struct Attrs {
    pub looping: bool,
    pub autoplay: bool,
    pub controls: bool,
}

/// Where a media element's media comes from (4.8.11.5, the resource
/// selection algorithm, reduced to one source).
pub enum Source {
    /// A file to fetch.
    Url(Url),
    /// A MediaSource (MSE "attaching to a media element"), through a
    /// blob URL from `URL.createObjectURL()` (given, for `currentSrc`) or
    /// `srcObject`.
    MediaSource(Rc<RefCell<MediaSource>>, String),
}

/// The state of one media element (4.8.11).
pub struct Element {
    pub network_state: u8,
    pub ready_state: u8,
    pub paused: bool,
    pub ended: bool,
    pub seeking: bool,
    /// In seconds; NaN before the metadata is known.
    pub duration: f64,
    pub video_size: (u32, u32),
    pub error: Option<Failure>,
    pub volume: f64,
    pub muted: bool,
    /// Browser-level tab mute (invisible to page scripts, overrides output mute).
    pub tab_muted: bool,
    pub playback_rate: f64,
    /// `preservesPitch`: change the speed of the sound without its pitch
    /// (true, the default) or with it (false).
    pub preserves_pitch: bool,
    pub current_src: String,
    /// The `src` (or chosen `<source>`) the last load used, as written:
    /// a change of it loads again.
    pub source_key: Option<String>,
    clock: SharedClock,
    /// Where to start once the metadata is in ("default playback start position").
    start_position: f64,
    loading: Option<Receiver<Result<crate::stream::Fetched, Failure>>>,
    /// The file the media comes from while it plays as it downloads
    /// (`stream.rs`): followed like a MediaSource.
    stream: Option<Arc<crate::stream::Stream>>,
    /// The video track's decoder and presenter, while there is one.
    video: Option<Video>,
    /// Where the presenter hands frames (the window), if anywhere: without
    /// one, [`Element::take_frame`] gives them out.
    sink: Option<FrameSink>,
    /// The presenter's `shown` when last ticked.
    shown_seen: u64,
    /// The audio track's output and decoder, while there is one.
    sound: Option<Sound>,
    /// Opening `sound` failed for this load; do not retry on every MSE tick.
    sound_failed: bool,
    /// How `sound` opens its output.
    pub audio_opener: AudioOpener,
    /// Waiting for the first frame after loading or seeking.
    awaiting_frame: bool,
    /// The "can autoplay flag".
    can_autoplay: bool,
    /// The picture changed (a new frame, or what the controls show).
    frame_changed: bool,
    last_timeupdate: Option<Instant>,
    /// `loadeddata` has fired since the last load.
    loaded_data: bool,
    /// The MediaSource the media comes from (MSE), while attached.
    mse: Option<Rc<RefCell<MediaSource>>>,
    /// MSE: a position to start decoding from once it is buffered.
    mse_pending: Option<f64>,
    /// MSE: the video and audio track buffers the decoders currently read,
    /// tracked separately so removals or SourceBuffer replacements only affect
    /// the track whose active read range was actually touched.
    mse_video_store: Option<Arc<FrameStore>>,
    mse_audio_store: Option<Arc<FrameStore>>,
    /// Events to fire, in order (each a simple event named so, at the element).
    pub events: Vec<&'static str>,
}

impl Drop for Element {
    /// A new load, or the element going away, detaches its MediaSource
    /// (MSE "detaching from a media element").
    fn drop(&mut self) {
        if let Some(ms) = self.mse.take()
            && let Ok(mut ms) = ms.try_borrow_mut()
        {
            ms.detach();
        }
        if let Some(stream) = self.stream.take() {
            stream.stop();
        }
    }
}

impl Element {
    pub fn new(muted: bool) -> Element {
        Element {
            network_state: NETWORK_EMPTY,
            ready_state: HAVE_NOTHING,
            paused: true,
            ended: false,
            seeking: false,
            duration: f64::NAN,
            video_size: (0, 0),
            error: None,
            volume: 1.0,
            muted,
            tab_muted: false,
            playback_rate: 1.0,
            preserves_pitch: true,
            current_src: String::new(),
            source_key: None,
            clock: SharedClock::default(),
            start_position: 0.0,
            loading: None,
            video: None,
            sink: None,
            shown_seen: 0,
            sound: None,
            sound_failed: false,
            audio_opener: default_opener,
            awaiting_frame: false,
            can_autoplay: true,
            frame_changed: false,
            last_timeupdate: None,
            loaded_data: false,
            mse: None,
            stream: None,
            mse_pending: None,
            mse_video_store: None,
            mse_audio_store: None,
            events: Vec::new(),
        }
    }

    /// The media element load algorithm (4.8.11.5), with the resource
    /// selection reduced to one source: `None` when the element has none.
    /// A file is fetched and demuxed on a thread of its own; a MediaSource
    /// is attached and opens (MSE "attaching to a media element").
    pub fn load(&mut self, source: Option<Result<Source, String>>, client: Arc<Client>, initiator: Option<Url>) {
        if self.loading.is_some() || self.network_state == NETWORK_LOADING {
            self.events.push("abort");
        }
        if self.network_state != NETWORK_EMPTY {
            self.events.push("emptied");
        }
        let muted = self.muted;
        let tab_muted = self.tab_muted;
        let (volume, rate, pitch) = (self.volume, self.playback_rate, self.preserves_pitch);
        let key = self.source_key.take();
        let events = std::mem::take(&mut self.events);
        let opener = self.audio_opener;
        let sink = self.sink.take();
        let had_video = self.video.is_some();
        *self = Element::new(muted);
        // Video::drop detaches the presenter under its lock. Clear only
        // after that handoff so no late frame from the old player can win.
        // Pausing, ending and seeking do not retire a resource this way.
        if had_video && let Some(sink) = &sink {
            sink(None);
        }
        self.tab_muted = tab_muted;
        self.audio_opener = opener;
        self.sink = sink;
        self.events = events;
        self.volume = volume;
        self.playback_rate = rate;
        self.preserves_pitch = pitch;
        self.clock.set_rate(rate.max(0.0), Instant::now());
        self.source_key = key;
        match source {
            None => {}
            Some(Err(text)) => {
                self.network_state = NETWORK_NO_SOURCE;
                self.error = Some(unsupported(format!("bad URL: {text}")));
                self.events.push("error");
            }
            Some(Ok(Source::MediaSource(ms, src))) => {
                self.current_src = src;
                self.network_state = NETWORK_LOADING;
                self.events.push("loadstart");
                // Only a closed MediaSource can be attached; otherwise this is
                // the "dedicated media source failure steps".
                if ms.borrow_mut().attach() {
                    self.mse = Some(ms);
                } else {
                    self.fail(unsupported("the MediaSource is already attached"));
                }
            }
            Some(Ok(Source::Url(url))) => {
                self.network_state = NETWORK_LOADING;
                self.current_src = url.to_string();
                self.events.push("loadstart");
                let (tx, rx) = mpsc::channel();
                self.loading = Some(rx);
                let spawned = std::thread::Builder::new().name("media fetch".into()).spawn(move || {
                    let _ = tx.send(crate::stream::fetch(&client, &url, initiator));
                });
                if spawned.is_err() {
                    self.loading = None;
                    self.fail((MEDIA_ERR_NETWORK, "could not start fetching".into()));
                }
            }
        }
    }

    fn fail(&mut self, (code, message): Failure) {
        self.network_state = if code == MEDIA_ERR_SRC_NOT_SUPPORTED { NETWORK_NO_SOURCE } else { NETWORK_IDLE };
        self.error = Some((code, message));
        self.loading = None;
        self.video = None;
        self.stop_sound();
        self.awaiting_frame = false;
        self.events.push("error");
    }

    /// Stop and close the audio output: the clock runs on the wall clock.
    fn stop_sound(&mut self) {
        if self.sound.take().is_some() {
            self.clock.set_master(None, Instant::now());
        }
    }

    /// The audio output drives the clock and plays: there is sound and the
    /// rate is in the audible range (outside it the sound is muted and the
    /// clock runs on the wall clock, as in Chrome and Firefox).
    fn sound_active(&self) -> bool {
        self.sound.is_some() && audible_rate(self.playback_rate)
    }

    fn start_clock(&mut self, now: Instant) {
        self.clock.start(now);
        if self.sound_active()
            && let Some(s) = &self.sound
        {
            s.output.play();
        }
        self.nudge_video();
    }

    fn stop_clock(&mut self, now: Instant) {
        self.clock.stop(now);
        if let Some(s) = &self.sound {
            s.output.pause();
        }
        self.nudge_video();
    }

    /// The clock changed: the video presenter looks again at once.
    fn nudge_video(&self) {
        if let Some(v) = &self.video {
            v.nudge();
        }
    }

    /// Start a video presenter for `player`, following the clock.
    fn start_video(&mut self, player: Player) {
        self.video = Some(Video::new(player, self.clock.clone(), self.sink.clone()));
    }

    /// Decode and show the video from `time` on (after a seek).
    fn seek_video(&mut self, time: f64) {
        if let Some(v) = &self.video {
            v.lock().seek(time);
            v.nudge();
            self.awaiting_frame = true;
        }
    }

    /// Hand video frames to `sink` as they come due, from a thread of their
    /// own (the window's path), instead of through [`Element::take_frame`].
    pub fn set_sink(&mut self, sink: FrameSink) {
        self.sink = Some(sink.clone());
        if let Some(v) = &mut self.video {
            v.set_sink(sink);
        }
    }

    /// Whether there is a picture to show.
    fn has_frame(&self) -> bool {
        self.video.as_ref().is_some_and(|v| v.lock().frame.is_some())
    }

    fn apply_volume(&self) {
        if let Some(s) = &self.sound {
            s.output.set_volume(self.volume as f32);
            s.output.set_muted(self.muted || self.tab_muted);
        }
    }

    /// Mute or unmute this element at the browser tab level without firing
    /// page-visible `volumechange` events.
    pub fn set_tab_muted(&mut self, muted: bool) {
        if self.tab_muted != muted {
            self.tab_muted = muted;
            self.apply_volume();
        }
    }

    /// True while this element is actively producing audio (regardless of tab mute).
    pub fn is_audible(&self) -> bool {
        !self.paused && !self.ended && self.sound_active() && !self.muted && self.volume > 0.0
    }

    #[cfg(test)]
    pub fn sound(&self) -> Option<&Sound> {
        self.sound.as_ref()
    }

    fn loaded(&mut self, media: Media, now: Instant) {
        self.loading = None;
        self.duration = if media.duration.is_finite() && media.duration > 0.0 { media.duration } else { f64::INFINITY };
        self.network_state = NETWORK_IDLE;
        self.ready_state = HAVE_METADATA;
        if let Some(v) = &media.video {
            self.video_size = (v.width, v.height);
        }
        self.events.extend(["durationchange", "loadedmetadata"]);
        let start = if self.duration.is_finite() { self.start_position.clamp(0.0, self.duration) } else { self.start_position.max(0.0) };
        self.clock.set(start, now);
        // Sound: an output for the audio track, which drives the clock.
        // Without one (no track we decode, or the output cannot open) the
        // wall clock runs, as for a silent video.
        if let Some(track) = media.audio {
            let track = Arc::unwrap_or_clone(track);
            let info = track.info();
            match Sound::start(info, FrameStore::complete(track.packets), start, self.playback_rate, self.preserves_pitch, self.audio_opener) {
                Ok(sound) => {
                    self.sound = Some(sound);
                    self.apply_volume();
                    if self.sound_active() {
                        let master = self.sound.as_ref().map(Sound::clock);
                        self.clock.set_master(master, now);
                    }
                }
                Err(e) => {
                    if audio_log() {
                        eprintln!("audio: no output ({e}): playing silently");
                    }
                }
            }
        } else if media.has_audio && audio_log() {
            eprintln!("audio: the audio track's codec is not supported: playing silently");
        }
        match media.video {
            Some(track) if !track.packets.is_empty() => {
                let track = Arc::unwrap_or_clone(track);
                self.start_video(Player::new(track.codec, FrameStore::complete(track.packets)));
                self.seek_video(start);
            }
            // Nothing to show (an `<audio>` element, or a video file with
            // only sound): the timeline runs with the sound, or on its own.
            _ => self.have_enough_data(),
        }
    }

    /// readyState reaches HAVE_ENOUGH_DATA (4.8.11.7).
    fn have_enough_data(&mut self) {
        if self.ready_state >= HAVE_ENOUGH_DATA {
            return;
        }
        self.ready_state = HAVE_ENOUGH_DATA;
        self.loaded_data = true;
        self.events.extend(["loadeddata", "canplay"]);
        if !self.paused {
            self.events.push("playing");
        }
        self.events.push("canplaythrough");
    }

    /// Change readyState after the metadata, with the events 4.8.11.7
    /// gives for each transition: `timeupdate` and `waiting` when playback
    /// stalls, `loadeddata` the first time there is a frame, `canplay`
    /// (and `playing` if not paused) when it can go on, `canplaythrough`.
    fn set_ready_state(&mut self, new: u8) {
        let old = self.ready_state;
        if new == old || old == HAVE_NOTHING {
            return;
        }
        if old >= HAVE_FUTURE_DATA && new <= HAVE_CURRENT_DATA && !self.paused && !self.ended && self.error.is_none() {
            self.events.extend(["timeupdate", "waiting"]);
        }
        self.ready_state = new;
        if new >= HAVE_CURRENT_DATA && !self.loaded_data {
            self.loaded_data = true;
            self.events.push("loadeddata");
        }
        if old <= HAVE_CURRENT_DATA && new >= HAVE_FUTURE_DATA {
            self.events.push("canplay");
            if !self.paused {
                self.events.push("playing");
            }
        }
        if new == HAVE_ENOUGH_DATA {
            self.events.push("canplaythrough");
        }
    }

    /// MSE: the metadata is in once every SourceBuffer has had its first
    /// initialization segment (MSE "initialization segment received"): open the decoders on the
    /// first video and audio track buffers, idle until the start position
    /// is buffered.
    /// The media comes from a MediaSource, or from a file that plays as it
    /// downloads: both grow, and are followed by [`Element::mse_tick`].
    fn growing(&self) -> bool {
        self.mse.is_some() || self.stream.is_some()
    }

    fn open_mse_audio(&mut self, info: AudioInfo, store: Arc<FrameStore>, now: Instant, seek_now: bool) {
        self.mse_audio_store = Some(store.clone());
        match Sound::open(info, store, self.audio_opener) {
            Ok(mut sound) => {
                sound.set_speed(self.playback_rate, self.preserves_pitch);
                if seek_now {
                    let pos = self.clock.now(now);
                    sound.seek(pos);
                }
                self.sound = Some(sound);
                self.apply_volume();
                if self.sound_active() {
                    let master = self.sound.as_ref().map(Sound::clock);
                    self.clock.set_master(master, now);
                    if self.clock.running()
                        && let Some(s) = &self.sound
                    {
                        s.output.play();
                    }
                }
            }
            Err(e) => {
                self.sound_failed = true;
                if audio_log() {
                    eprintln!("audio: no output ({e}): playing silently");
                }
            }
        }
    }

    #[allow(clippy::type_complexity)]
    fn mse_metadata(&mut self, d: f64, audio: Option<(AudioInfo, Arc<FrameStore>)>, video: Option<(VideoCodec, (u32, u32), Arc<FrameStore>)>, now: Instant) {
        self.duration = if d.is_nan() { f64::INFINITY } else { d };
        self.ready_state = HAVE_METADATA;
        self.events.extend(["durationchange", "loadedmetadata"]);
        let start = if self.duration.is_finite() { self.start_position.clamp(0.0, self.duration) } else { self.start_position.max(0.0) };
        self.clock.set(start, now);
        self.mse_video_store = None;
        self.mse_audio_store = None;
        if let Some((info, store)) = audio {
            self.open_mse_audio(info, store, now, false);
        }
        if let Some((codec, size, store)) = video {
            self.video_size = size;
            self.mse_video_store = Some(store.clone());
            self.start_video(Player::new(codec, store));
        }
        self.mse_pending = Some(start);
        if let Some(v) = &self.video {
            v.lock().holding = true;
        }
    }

    /// MSE: follow the attached MediaSource (MSE "HTMLMediaElement extensions" and the
    /// "SourceBuffer monitoring"): errors from `endOfStream()`,
    /// metadata, the duration, decoding that starts (after loading or a
    /// seek) only once the position is buffered, and readyState from what
    /// is buffered around the current position.
    fn mse_tick(&mut self, now: Instant) {
        let (d, ended, buffered);
        let mut late_audio = None;
        let mut switched_video = None;
        if let Some(ms) = self.mse.clone() {
            let Ok(mut ms) = ms.try_borrow_mut() else { return };
            if let Some(e) = ms.take_failure() {
                let failure = e.failure(self.ready_state >= HAVE_METADATA);
                drop(ms);
                self.fail(failure);
                return;
            }
            if self.error.is_some() {
                return;
            }
            if self.ready_state == HAVE_NOTHING {
                if ms.initialized() {
                    let (d, audio, video) = (ms.duration(), ms.audio_track(), ms.video_track());
                    self.mse_metadata(d, audio, video, now);
                } else {
                    return;
                }
            } else {
                if self.sound.is_none() && !self.sound_failed {
                    late_audio = ms.audio_track();
                }
                if let Some((codec, size, store)) = ms.video_track()
                    && (self.video.is_none() || self.mse_video_store.as_ref().is_none_or(|cur| !Arc::ptr_eq(cur, &store)))
                {
                    switched_video = Some((codec, size, store));
                }
            }
            (d, ended, buffered) = (ms.duration(), ms.ready_state() == ReadyState::Ended, ms.buffered());
        } else if let Some(stream) = self.stream.clone() {
            if let Some(failure) = stream.take_failure() {
                self.fail(failure);
                return;
            }
            if self.error.is_some() {
                return;
            }
            if self.ready_state == HAVE_NOTHING {
                self.mse_metadata(stream.duration(), stream.audio_track(), stream.video_track(), now);
            }
            (d, ended, buffered) = (stream.duration(), stream.ended(), stream.buffered());
        } else {
            return;
        }
        if let Some((info, store)) = late_audio {
            self.open_mse_audio(info, store, now, self.mse_pending.is_none());
        }
        if let Some((codec, size, store)) = switched_video {
            let pos = self.clock.now(now);
            self.video_size = size;
            self.mse_video_store = Some(store.clone());
            self.start_video(Player::new(codec, store));
            if let Some(v) = &self.video {
                if self.mse_pending.is_some() {
                    v.lock().holding = true;
                } else {
                    v.lock().seek(pos);
                    v.nudge();
                }
            }
        }
        if !d.is_nan() && d != self.duration {
            self.duration = d;
            self.events.push("durationchange");
            if self.clock.now(now) > d {
                self.clock.set(d, now);
            }
        }
        self.network_state = if ended { NETWORK_IDLE } else { NETWORK_LOADING };
        // Frames removed under the decoders (remove(), or replaced by an
        // append): only re-seek if the removal overlaps what a decoder has
        // already read at or after the current position. Future segment
        // replacements past the decoder's read head are picked up naturally
        // without stalling playback or flushing audio.
        let position = self.clock.now(now);
        let range_at = |t: f64| buffered.iter().copied().find(|r| r.0 - MSE_GAP <= t && t <= r.1 + 1e-6);
        let overlaps_active = |rem: Option<(f64, f64)>, head: f64| {
            let active_end = head.max(position + 1e-3);
            rem.is_some_and(|(start, end)| end > position + 1e-4 && start < active_end - 1e-4)
        };
        let video_hit = self.mse_video_store.as_ref().is_some_and(|s| {
            let (rem, head) = s.take_removed_and_head();
            overlaps_active(rem, head)
        });
        let audio_hit = self.mse_audio_store.as_ref().is_some_and(|s| {
            let (rem, head) = s.take_removed_and_head();
            overlaps_active(rem, head)
        });
        if (video_hit || audio_hit) && self.mse_pending.is_none() {
            if range_at(position).is_none() {
                self.mse_pending = Some(position);
                if let Some(v) = &self.video {
                    let mut p = v.lock();
                    p.holding = true;
                    p.awaiting = false;
                }
            } else {
                if audio_hit && let Some(s) = &mut self.sound {
                    s.seek(position);
                }
                if video_hit && let Some(v) = &self.video {
                    v.lock().seek(position);
                    v.nudge();
                }
            }
        }
        if let Some(t) = self.mse_pending
            && range_at(t).is_some()
        {
            self.mse_pending = None;
            if let Some(s) = &mut self.sound {
                s.seek(t);
            }
            self.clock.set(t, now);
            self.seek_video(t);
        }
        let target = if self.mse_pending.is_some() || self.awaiting_frame {
            HAVE_METADATA
        } else {
            let pos = self.current_time(now);
            let last = buffered.last().map_or(f64::NAN, |r| r.1);
            match range_at(pos) {
                None => HAVE_METADATA,
                Some(r) if (ended && r.1 >= last) || r.1 - pos >= MSE_ENOUGH => HAVE_ENOUGH_DATA,
                Some(r) if r.1 - pos > MSE_FUTURE => HAVE_FUTURE_DATA,
                Some(_) => HAVE_CURRENT_DATA,
            }
        };
        self.set_ready_state(target);
    }

    /// `getVideoPlaybackQuality()` (Media Playback Quality): video frames
    /// that came due and those dropped because decoding fell behind.
    pub fn playback_quality(&self) -> (u64, u64) {
        self.video.as_ref().map_or((0, 0), |v| {
            let p = v.lock();
            (p.player.total_frames, p.player.dropped_frames)
        })
    }

    /// `buffered` (4.8.11.4; MSE "HTMLMediaElement extensions" for a MediaSource): the whole file
    /// once it is loaded.
    pub fn buffered(&self) -> Vec<(f64, f64)> {
        match (&self.mse, &self.stream) {
            (Some(ms), _) => ms.try_borrow().map_or_else(|_| Vec::new(), |ms| ms.buffered()),
            (None, Some(stream)) => stream.buffered(),
            (None, None) if self.ready_state >= HAVE_METADATA && self.duration.is_finite() => vec![(0.0, self.duration)],
            (None, None) => Vec::new(),
        }
    }

    /// `seekable` (4.8.11.9; MSE "HTMLMediaElement extensions" for a MediaSource).
    pub fn seekable(&self) -> Vec<(f64, f64)> {
        match &self.mse {
            Some(ms) => ms.try_borrow().map_or_else(|_| Vec::new(), |ms| ms.seekable()),
            // A file that plays as it downloads can be sought anywhere:
            // the download goes there.
            None if self.stream.is_some() && self.ready_state >= HAVE_METADATA && self.duration.is_finite() => vec![(0.0, self.duration)],
            None => self.buffered(),
        }
    }

    /// The official playback position: `currentTime`.
    pub fn current_time(&self, now: Instant) -> f64 {
        let t = self.clock.now(now).max(0.0);
        if self.ready_state == HAVE_NOTHING {
            self.start_position
        } else if self.duration.is_finite() {
            t.min(self.duration)
        } else {
            t
        }
    }

    /// The end of what is buffered (the whole file, once loaded).
    pub fn buffered_end(&self) -> f64 {
        self.buffered().last().map_or(0.0, |r| r.1)
    }

    /// `play()` (4.8.11.8, "internal play steps"). Returns:
    /// - `0`: waiting for enough data (`ready_state < HAVE_FUTURE_DATA`)
    /// - `1`: already playing (`!paused && ready_state >= HAVE_FUTURE_DATA`),
    ///        so the `play()` promise resolves via microtask
    /// - `2`: transitioned to playing with `ready_state >= HAVE_FUTURE_DATA`
    ///        and queued `"playing"` ("notify about playing"): pending play
    ///        promises are taken synchronously so a subsequent `pause()` will
    ///        not reject them, and they resolve when `"playing"` fires.
    pub fn play(&mut self, now: Instant) -> u8 {
        if self.ended || (self.duration.is_finite() && self.ready_state >= HAVE_METADATA && self.current_time(now) >= self.duration) {
            self.seek(0.0, now);
        }
        self.can_autoplay = false;
        if self.paused {
            self.paused = false;
            self.frame_changed |= self.has_frame();
            self.events.push("play");
            if self.ready_state < HAVE_FUTURE_DATA {
                self.events.push("waiting");
                0
            } else {
                self.events.push("playing");
                2
            }
        } else if self.ready_state >= HAVE_FUTURE_DATA {
            1
        } else {
            0
        }
    }

    /// `pause()` (4.8.11.8, "internal pause steps").
    pub fn pause(&mut self, now: Instant) {
        self.can_autoplay = false;
        if !self.paused {
            self.paused = true;
            self.stop_clock(now);
            self.frame_changed |= self.has_frame();
            self.events.extend(["timeupdate", "pause"]);
        }
    }

    /// Seek to `time` (4.8.11.9): decoding restarts at the key frame
    /// before it and runs forward to it.
    pub fn seek(&mut self, time: f64, now: Instant) {
        let time = if time.is_finite() { time.max(0.0) } else { 0.0 };
        if self.ready_state == HAVE_NOTHING {
            self.start_position = time;
            return;
        }
        let time = if self.duration.is_finite() { time.min(self.duration) } else { time };
        self.seeking = true;
        self.ended = false;
        self.events.push("seeking");
        if self.growing() {
            if let Some(stream) = &self.stream {
                stream.seek(time);
            }
            // MSE: decoding restarts once the target is buffered
            // ([`Element::mse_tick`]); until then readyState is HAVE_METADATA.
            self.mse_pending = Some(time);
            self.awaiting_frame = false;
            if let Some(v) = &self.video {
                let mut p = v.lock();
                p.holding = true;
                p.awaiting = false;
            }
            self.stop_clock(now);
            if let Some(s) = &mut self.sound {
                s.flush(time);
            }
            self.clock.set(time, now);
            return;
        }
        // The sound is flushed first, so the clock reads the new position.
        if let Some(s) = &mut self.sound {
            s.seek(time);
        }
        self.clock.set(time, now);
        self.seek_video(time);
    }

    /// `playbackRate`. Within [`MIN_AUDIBLE_RATE`]..=[`MAX_AUDIBLE_RATE`]
    /// the sound plays at the rate ([`Speed`]) and drives the clock;
    /// outside it the sound pauses (muted) and the wall clock runs at the
    /// rate. See [`Element::reanchor_sound`] for how a change keeps the
    /// position continuous.
    pub fn set_rate(&mut self, rate: f64, now: Instant) {
        if rate.is_finite() && rate != self.playback_rate {
            let was = self.sound_active();
            self.playback_rate = rate;
            let is = self.sound_active();
            if was && !is {
                self.clock.set_master(None, now);
                if let Some(s) = &mut self.sound {
                    s.set_speed(rate, self.preserves_pitch);
                    s.output.pause();
                }
            } else if is {
                self.reanchor_sound(now);
            } else if let Some(s) = &mut self.sound {
                s.set_speed(rate, self.preserves_pitch);
            }
            self.clock.set_rate(rate.max(0.0), now);
            self.nudge_video();
            self.events.push("ratechange");
        }
    }

    /// `preservesPitch`: takes effect at once if the sound is playing at a
    /// rate other than 1.
    pub fn set_preserves_pitch(&mut self, preserves: bool, now: Instant) {
        if preserves != self.preserves_pitch {
            self.preserves_pitch = preserves;
            if self.sound_active() && self.playback_rate != 1.0 {
                self.reanchor_sound(now);
            } else if let Some(s) = &mut self.sound {
                s.set_speed(self.playback_rate, preserves);
            }
        }
    }

    /// Put the sound on the current rate and pitch mode at the current
    /// position: like a seek to where the clock is now, the output is
    /// flushed (to frame 0, mapped to this position) and decoding restarts
    /// here through a fresh speed change at the new rate. The clock reads
    /// the same position just before and just after, so it does not jump,
    /// and the new rate is heard at once rather than after the
    /// [`AUDIO_QUEUE_SECONDS`] already queued; the price is a few
    /// milliseconds of silence while the decoder refills the output (the
    /// clock waits for it, as after a seek).
    fn reanchor_sound(&mut self, now: Instant) {
        let position = self.clock.now(now);
        let (rate, pitch) = (self.playback_rate, self.preserves_pitch);
        let pending = self.mse_pending.is_some();
        let Some(s) = &mut self.sound else { return };
        s.set_speed(rate, pitch);
        if pending {
            // MSE: decoding starts once the pending position is buffered.
            s.flush(position);
        } else {
            s.seek(position);
        }
        let master = self.sound.as_ref().map(Sound::clock);
        self.clock.set_master(master, now);
        if self.clock.running()
            && let Some(s) = &self.sound
        {
            s.output.play();
        }
    }

    /// `volume` and `muted`, applied to the audio output (with a short ramp).
    pub fn set_volume(&mut self, volume: f64, muted: bool) {
        if volume != self.volume || muted != self.muted {
            self.volume = volume;
            self.muted = muted;
            self.apply_volume();
            self.events.push("volumechange");
        }
    }

    /// Whether the element is "potentially playing" (4.8.11.8): the clock runs.
    fn potentially_playing(&self) -> bool {
        !self.paused && !self.ended && !self.seeking && self.ready_state >= HAVE_FUTURE_DATA && self.error.is_none()
    }

    /// Bring the element up to `now`: take what the network and the
    /// decoder have delivered, start or stop the clock, notice the end,
    /// and queue events. Returns when it wants to be ticked again.
    pub fn tick(&mut self, now: Instant, attrs: Attrs) -> Option<Instant> {
        let mut wake: Option<Instant> = None;
        let mut want = |at: Instant| wake = Some(wake.map_or(at, |w: Instant| w.min(at)));
        if let Some(rx) = &self.loading {
            match rx.try_recv() {
                Ok(Ok(crate::stream::Fetched::Whole(media))) => self.loaded(media, now),
                Ok(Ok(crate::stream::Fetched::Stream(stream))) => {
                    self.loading = None;
                    self.stream = Some(stream);
                }
                Ok(Err(failure)) => self.fail(failure),
                Err(TryRecvError::Empty) => want(now + POLL),
                Err(TryRecvError::Disconnected) => self.fail((MEDIA_ERR_NETWORK, "fetch failed".into())),
            }
        }
        if self.growing() {
            self.mse_tick(now);
            // Stream downloads arrive from a background thread and need fast
            // polling; paused pure-MSE elements are poked synchronously on every
            // JS SourceBuffer mutation, so poll lightly when idle.
            if self.stream.is_some() || !self.paused || self.clock.running() || self.seeking {
                want(now + POLL);
            } else {
                want(now + Duration::from_millis(250));
            }
        }
        // Autoplay (4.8.11.8): once enough data is there.
        if attrs.autoplay && self.can_autoplay && self.paused && self.ready_state >= HAVE_ENOUGH_DATA && self.error.is_none() {
            self.can_autoplay = false;
            if autoplay_allowed(self.muted || self.tab_muted, self.volume) {
                self.paused = false;
                self.events.extend(["play", "playing"]);
            }
        }
        // The frame due now. With a sink, the presenter's thread shows
        // frames as they come due; this only follows what it did.
        let presented = self.video.as_ref().map(|v| {
            let mut p = v.lock();
            p.controls = attrs.controls;
            p.paused = self.paused;
            p.duration = self.duration;
            p.present(now);
            let size = p.frame.as_ref().map(VideoPicture::size);
            (p.shown, size, std::mem::take(&mut p.arrived), p.player.failed.take(), p.player.end_of_stream, v.threaded())
        });
        if let Some((shown, size, arrived, failed, end_of_stream, threaded)) = presented {
            if shown != self.shown_seen {
                self.shown_seen = shown;
                if let Some(size) = size {
                    self.video_size = size;
                }
                self.frame_changed |= !threaded;
            }
            if arrived && self.awaiting_frame {
                self.awaiting_frame = false;
                if self.seeking {
                    self.seeking = false;
                    self.events.extend(["timeupdate", "seeked"]);
                }
                if !self.growing() {
                    self.have_enough_data();
                } else {
                    self.mse_tick(now);
                }
                if attrs.autoplay && self.can_autoplay && self.paused && self.ready_state >= HAVE_ENOUGH_DATA {
                    self.can_autoplay = false;
                    if autoplay_allowed(self.muted || self.tab_muted, self.volume) {
                        self.paused = false;
                        self.events.extend(["play", "playing"]);
                    }
                }
            }
            if let Some(e) = failed {
                self.fail((MEDIA_ERR_DECODE, e));
            } else if self.awaiting_frame && end_of_stream {
                // Seeked past the last frame: nothing new to show.
                self.awaiting_frame = false;
                if let Some(v) = &self.video {
                    v.lock().awaiting = false;
                }
                if self.seeking {
                    self.seeking = false;
                    self.events.extend(["timeupdate", "seeked"]);
                }
                if !self.growing() {
                    self.have_enough_data();
                } else {
                    self.mse_tick(now);
                }
            }
        } else if self.seeking && self.ready_state >= HAVE_METADATA && self.mse_pending.is_none() {
            self.seeking = false;
            self.events.extend(["timeupdate", "seeked"]);
        }
        if self.awaiting_frame {
            want(now + POLL);
        }
        // The clock runs exactly while the element is potentially playing.
        let run = self.potentially_playing();
        if run && !self.clock.running() {
            self.start_clock(now);
            self.last_timeupdate = Some(now);
        } else if !run && self.clock.running() {
            self.stop_clock(now);
        }
        if self.clock.running() {
            let position = self.clock.now(now);
            // Reaching the end (4.8.11.8, "when the current playback
            // position reaches the end of the media resource").
            if self.duration.is_finite() && position >= self.duration && self.playback_rate > 0.0 {
                if attrs.looping {
                    self.seek(0.0, now);
                } else {
                    self.stop_clock(now);
                    self.clock.set(self.duration, now);
                    self.ended = true;
                    self.events.push("timeupdate");
                    if !self.paused {
                        self.paused = true;
                        self.events.push("pause");
                    }
                    self.events.push("ended");
                    self.frame_changed |= self.has_frame();
                }
                return Some(now + POLL);
            }
            let last = *self.last_timeupdate.get_or_insert(now);
            if now >= last + TIMEUPDATE_INTERVAL {
                self.events.push("timeupdate");
                self.last_timeupdate = Some(now);
            }
            want(self.last_timeupdate.unwrap_or(now) + TIMEUPDATE_INTERVAL);
            let rate = self.playback_rate.max(1e-3);
            let after = |t: f64| now + Duration::from_secs_f64(((t - position) / rate).clamp(0.0, 3600.0));
            if self.duration.is_finite() {
                want(after(self.duration));
            }
            // Without a presenter thread, frames are shown on these ticks.
            if let Some(v) = self.video.as_ref().filter(|v| !v.threaded()) {
                let p = v.lock();
                if p.player.starved() {
                    want(now + POLL);
                } else if let Some(due) = p.player.next_due() {
                    want(after(due));
                }
                // Controls show the position: redraw them as it moves (the
                // presenter's thread draws them on every frame).
                if attrs.controls && p.frame.is_some() {
                    self.frame_changed = true;
                }
            }
        }
        wake
    }

    /// Toggle playback from a click on the controls.
    pub fn toggle(&mut self, now: Instant) {
        if self.paused {
            self.play(now);
        } else {
            self.pause(now);
        }
    }

    /// The picture to show, if it changed since last asked, with the
    /// controls drawn over it when `controls` is set. With a sink, the
    /// presenter hands pictures over itself (this one too, if it changed)
    /// and this gives none.
    pub fn take_frame(&mut self, controls: bool, now: Instant) -> Option<Image> {
        let changed = std::mem::take(&mut self.frame_changed);
        let v = self.video.as_ref()?;
        let mut p = v.lock();
        p.controls = controls;
        p.paused = self.paused;
        p.duration = self.duration;
        if v.threaded() {
            if changed {
                p.deliver(now);
            }
            return None;
        }
        if changed { p.picture(now) } else { None }
    }
}

/// Whether sound plays at playback rate `rate`.
fn audible_rate(rate: f64) -> bool {
    (MIN_AUDIBLE_RATE..=MAX_AUDIBLE_RATE).contains(&rate)
}

/// The `controls` overlay (4.8.11.13 leaves its look to the browser): a
/// dark band along the bottom with a play or pause sign and a time bar,
/// drawn into the picture itself so it scales with the video.
pub fn draw_controls(image: &mut Image, paused: bool, progress: f32) {
    let (w, h) = (image.width as i32, image.height as i32);
    if w < 8 || h < 8 {
        return;
    }
    let band = (h / 6).clamp(6, 40);
    let mut blend = |x: i32, y: i32, rgb: [u8; 3], a: u32| {
        if x < 0 || y < 0 || x >= w || y >= h {
            return;
        }
        let o = ((y * w + x) * 4) as usize;
        for (c, &v) in image.rgba[o..o + 3].iter_mut().zip(&rgb) {
            *c = ((u32::from(*c) * (255 - a) + u32::from(v) * a) / 255) as u8;
        }
    };
    for y in h - band..h {
        for x in 0..w {
            blend(x, y, [0, 0, 0], 140);
        }
    }
    let icon = band * 3 / 5;
    let (ix, iy) = (band / 4, h - band + (band - icon) / 2);
    for dy in 0..icon {
        for dx in 0..icon {
            let inside = if paused {
                // â–¶: a triangle pointing right.
                let half = icon as f32 / 2.0;
                (dx as f32) <= (half - (dy as f32 + 0.5 - half).abs()) * 2.0
            } else {
                // âšâš: two bars.
                let bar = (icon / 3).max(1);
                dx < bar || dx >= icon - bar
            };
            if inside {
                blend(ix + dx, iy + dy, [255, 255, 255], 255);
            }
        }
    }
    let (tx0, tx1) = (ix + icon + band / 3, w - band / 3);
    let ty = h - band / 2;
    let thick = (band / 8).max(1);
    let filled = tx0 + ((tx1 - tx0) as f32 * progress.clamp(0.0, 1.0)) as i32;
    for x in tx0..tx1 {
        for y in ty - thick / 2..ty - thick / 2 + thick {
            if x < filled {
                blend(x, y, [255, 255, 255], 255);
            } else {
                blend(x, y, [160, 160, 160], 200);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn can_play_type_advertises_what_we_decode() {
        assert_eq!(can_play_type("video/webm"), "maybe");
        assert_eq!(can_play_type("video/webm; codecs=\"vp8\""), "probably");
        assert_eq!(can_play_type("video/webm; codecs=\"vp9, opus\""), "probably");
        assert_eq!(can_play_type("VIDEO/WEBM; codecs=vp8,vorbis"), "probably");
        assert_eq!(can_play_type("video/webm; codecs=\"av01.0.05M.08\""), "");
        assert_eq!(can_play_type("video/webm; codecs=\"opus\""), "");
        assert_eq!(can_play_type("video/mp4"), "");
        assert_eq!(can_play_type("video/mp4; codecs=\"avc1.42E01E\""), "");
        assert_eq!(can_play_type("video/mp4; codecs=\"vp09.00.10.08\""), "probably");
        assert_eq!(can_play_type("video/mp4; codecs=\"vp09.02.10.10\""), "");
        assert_eq!(can_play_type("audio/ogg"), "maybe");
        assert_eq!(can_play_type("audio/ogg; codecs=vorbis"), "probably");
        assert_eq!(can_play_type("audio/ogg; codecs=\"opus\""), "probably");
        assert_eq!(can_play_type("audio/ogg; codecs=flac"), "");
        assert_eq!(can_play_type("video/ogg; codecs=\"theora, vorbis\""), "");
        assert_eq!(can_play_type("audio/webm"), "maybe");
        assert_eq!(can_play_type("audio/webm; codecs=opus"), "probably");
        assert_eq!(can_play_type("audio/webm; codecs=\"vorbis\""), "probably");
        assert_eq!(can_play_type("audio/webm; codecs=vp8"), "");
        assert_eq!(can_play_type(""), "");
    }

    #[test]
    fn clock_runs_pauses_and_seeks() {
        let t0 = Instant::now();
        let mut c = MediaClock::default();
        assert_eq!(c.now(t0), 0.0);
        c.start(t0);
        let t1 = t0 + Duration::from_millis(500);
        assert!((c.now(t1) - 0.5).abs() < 1e-9);
        c.stop(t1);
        assert!((c.now(t1 + Duration::from_secs(3)) - 0.5).abs() < 1e-9);
        c.set(2.0, t1);
        c.set_rate(2.0, t1);
        c.start(t1);
        assert!((c.now(t1 + Duration::from_millis(250)) - 2.5).abs() < 1e-9);
        struct Fixed;
        impl ClockSource for Fixed {
            fn position(&self) -> Option<f64> {
                Some(7.0)
            }
        }
        c.set_master(Some(Box::new(Fixed)), t1);
        assert_eq!(c.now(t1), 7.0);
        // A master that stops knowing: the wall clock carries on from the
        // last position it gave.
        struct Gone;
        impl ClockSource for Gone {
            fn position(&self) -> Option<f64> {
                None
            }
        }
        c.set_master(Some(Box::new(Gone)), t1);
        assert!((c.now(t1 + Duration::from_millis(500)) - 8.0).abs() < 1e-9);
    }

    #[test]
    fn malformed_files_are_errors_not_panics() {
        assert!(demux(b"").is_err());
        assert!(demux(&[0x1A, 0x45, 0xDF, 0xA3, 0xFF, 0x00]).is_err());
        assert!(demux(b"\0\0\0\x08ftyp").is_err());
        let mut junk = vec![0x1A, 0x45, 0xDF, 0xA3];
        junk.extend((0..2000u32).map(|i| (i * 7919 % 251) as u8));
        assert!(demux(&junk).is_err());
    }

    #[test]
    fn seek_points_start_at_the_key_frame_before() {
        let p = |pts: f64, keyframe: bool| Packet { dts: None, pts, keyframe, discard: 0.0, data: Vec::new(), codec: None };
        let store = FrameStore::complete(vec![p(0.0, true), p(0.1, false), p(0.2, false), p(0.3, true), p(0.4, false)]);
        let at = |time: f64| store.video_start(time).map(|(a, b)| ((a.pts * 10.0).round() as i32, (b.pts * 10.0).round() as i32));
        assert_eq!(at(0.0), Some((0, 0)));
        assert_eq!(at(0.25), Some((0, 2)));
        assert_eq!(at(0.35), Some((3, 3)));
        assert_eq!(at(9.0), Some((3, 4)));
        assert_eq!(at(-1.0), Some((0, 0)));
        assert!(FrameStore::new().video_start(0.0).is_none());
    }

    #[test]
    fn frame_store_reads_forward_while_frames_come_and_go() {
        let p = |pts: f64, keyframe: bool| Packet { dts: None, pts, keyframe, discard: 0.0, data: vec![(pts * 10.0) as u8], codec: None };
        let store = FrameStore::new();
        assert!(matches!(store.next(Cursor::START), Next::Wait));
        store.insert(p(0.2, false), 0.3);
        store.insert(p(0.0, true), 0.1);
        store.insert(p(0.1, false), 0.2);
        // In time order, whatever the insertion order.
        let mut at = Cursor::START;
        let mut seen = Vec::new();
        while let Next::Frame(c, packet) = store.next(at) {
            seen.push(packet.data[0]);
            at = c.after();
        }
        assert_eq!(seen, [0, 1, 2]);
        // At the end: more may come, until the store has ended.
        assert!(matches!(store.next(at), Next::Wait));
        store.insert(p(1.0, true), 1.1);
        assert!(matches!(store.next(at), Next::Frame(_, ref q) if q.data[0] == 10));
        assert_eq!(store.ranges(), [(0.0, 0.3), (1.0, 1.1)]);
        // Removing 0.1 takes 0.2 with it (it depends on 0.1), not the next key frame.
        assert!(store.remove(0.1, 0.15, true));
        assert_eq!(store.times(), [0.0, 1.0]);
        assert_eq!(store.take_removed(), Some(0.3));
        assert_eq!(store.take_removed(), None);
        store.set_ended(true);
        let after_last = Cursor { pts: 1.0, id: u64::MAX };
        assert!(matches!(store.next(after_last), Next::End));
        // Audio does not step back across a buffered-range gap into an earlier range,
        // and within a contiguous range starts a pre-roll and one packet before the target.
        assert_eq!(store.audio_start(1.05, 0.0).pts, 1.0);
        store.insert(p(0.9, true), 1.0);
        assert_eq!(store.audio_start(1.05, 0.0).pts, 0.9);
    }

    #[test]
    fn controls_draw_inside_the_picture() {
        let mut image = Image { width: 64, height: 48, rgba: vec![255; 64 * 48 * 4] };
        draw_controls(&mut image, true, 0.5);
        // The band along the bottom is darker than the picture above it.
        let at = |x: usize, y: usize| image.rgba[(y * 64 + x) * 4];
        assert_eq!(at(32, 10), 255);
        assert!(at(63, 47) < 200);
    }

    // ----- Sound ------------------------------------------------------------------------------

    /// 1 s of a 440 Hz sine, mono Opus at 24 kb/s, made with ffmpeg
    /// (`-f lavfi -i sine=frequency=440:sample_rate=48000:duration=1 -c:a libopus -b:a 24k -ac 1`).
    const AUDIO_OPUS: &[u8] = include_bytes!("../testdata/audio-opus.webm");
    /// `clip-vp8.webm` (2 s of VP8, 10 fps) with 1 s of a 660 Hz sine as
    /// stereo Opus (`-map 0:v -map 1:a -c:v copy -c:a libopus -b:a 24k -ac 2`).
    const CLIP_OPUS: &[u8] = include_bytes!("../testdata/clip-vp8-opus.webm");
    const RATE: f64 = 48_000.0;

    /// A null output that only moves when the test pumps it.
    fn manual(rate: u32, channels: u16) -> Result<AudioOutput, AudioError> {
        AudioOutput::open_null(rate, channels, 48_000, crate::audio::NullClock::Manual)
    }

    fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(Instant::now() < until, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn element(file: &[u8], muted: bool) -> Element {
        let mut e = Element::new(muted);
        e.audio_opener = manual;
        e.loaded(demux(file).expect("demux"), Instant::now());
        e
    }

    /// When the next decoded frame is due, if one is ready.
    fn next_due(e: &Element) -> Option<f64> {
        e.video.as_ref().and_then(|v| v.lock().player.next_due())
    }

    fn queued(e: &Element) -> usize {
        e.sound().unwrap().output().queued_frames()
    }

    fn pushed(e: &Element) -> u64 {
        e.sound().unwrap().pushed.load(Ordering::Relaxed)
    }

    /// Play `frames` of sound, waiting for the decoder whenever the queue
    /// runs short so no underrun happens.
    fn pump(e: &mut Element, frames: usize) {
        let mut left = frames;
        while left > 0 {
            let n = left.min(960);
            wait_for("decoded sound", || queued(e) >= n);
            e.sound().unwrap().output().pump(n);
            left -= n;
        }
    }

    #[test]
    fn demux_finds_the_audio_tracks() {
        let m = demux(AUDIO_OPUS).unwrap();
        assert!(m.video.is_none() && m.has_audio);
        let a = m.audio.expect("an Opus track");
        assert!(matches!(a.codec, AudioCodec::Opus(_)));
        assert_eq!((a.rate, a.channels), (48_000, 1));
        // The codec delay (pre-skip, 312 samples from libopus) is taken
        // off the packet times: the first packet starts before 0.
        assert!((a.packets[0].pts + 312.0 / RATE).abs() < 1e-6, "{}", a.packets[0].pts);
        assert!(a.packets.last().unwrap().discard > 0.0, "the last packet's padding is known");
        assert!((m.duration - 1.0).abs() < 0.02, "{}", m.duration);

        let m = demux(CLIP_OPUS).unwrap();
        assert!(m.video.is_some());
        assert_eq!(m.audio.as_ref().map(|a| a.channels), Some(2));
        assert!((m.duration - 2.0).abs() < 0.02, "{}", m.duration);
    }

    #[test]
    fn opus_track_decodes_to_the_sine() {
        let a = demux(AUDIO_OPUS).unwrap().audio.unwrap();
        let mut d = AudioDecoder::new(&a.codec).unwrap();
        let pcm: Vec<f32> = a.packets.iter().flat_map(|p| d.decode(&p.data, 1)).collect();
        // Skip the pre-skip and the encoder's start-up, count zero crossings over 0.5 s.
        let s = &pcm[312 + 4800..312 + 4800 + 24_000];
        let crossings = s.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count();
        assert!((430..=450).contains(&crossings), "{crossings} crossings: not 440 Hz");
        let peak = s.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!(peak > 0.05 && peak < 1.0, "peak {peak}");
    }

    /// How fast the system's H.264 decoder is on a file given in
    /// `SLOP_H264_BENCH` (run with `--ignored --nocapture`): milliseconds
    /// per frame to decode, and to turn the picture into RGBA as the
    /// decode thread does. For choosing the sizes `isTypeSupported` offers.
    #[test]
    #[ignore]
    fn system_h264_decoding_speed() {
        let Some(path) = std::env::var_os("SLOP_H264_BENCH") else { return };
        if !crate::sysdec::use_in_test() {
            eprintln!("no system H.264 decoder: skipped");
            return;
        }
        let media = demux(&std::fs::read(path).unwrap()).unwrap();
        let video = media.video.unwrap();
        let mut packets = video.packets.clone();
        packets.sort_by(|a, b| a.dts.unwrap().total_cmp(&b.dts.unwrap()));
        let mut codec = Codec::new(&video.codec).unwrap();
        let started = Instant::now();
        let mut pictures: Vec<(f64, VideoPicture)> = packets.iter().flat_map(|p| codec.decode_packet(p).unwrap()).collect();
        pictures.extend(codec.finish());
        let decode = started.elapsed().as_secs_f64() * 1000.0 / pictures.len() as f64;
        let started = Instant::now();
        let pixels: usize = pictures.iter().map(|p| p.1.to_image().rgba.len()).sum();
        let convert = started.elapsed().as_secs_f64() * 1000.0 / pictures.len() as f64;
        eprintln!("{}x{}: {} frames, decode {decode:.2} ms/frame, to RGBA {convert:.2} ms/frame ({} MB)", video.width, video.height, pictures.len(), pixels / 1_000_000);
        assert_eq!(pictures.len(), packets.len());
    }

    /// H.264 with B-frames and AAC through the system's decoders (skipped
    /// on machines without them): the frames are stored in presentation
    /// order with their decode times, decoded in decode order, and come out
    /// in presentation order; the sound is the 440 Hz tone of the clip (1 s
    /// of 64x48 `testsrc` at 25 frames a second, made with ffmpeg).
    #[test]
    fn system_decoders_play_h264_and_aac() {
        if !crate::sysdec::use_in_test() {
            eprintln!("no system H.264/AAC decoder: skipped");
            return;
        }
        let media = demux(include_bytes!("../testdata/clip-h264-aac.mp4")).unwrap();
        let video = media.video.unwrap();
        assert!(matches!(video.codec, VideoCodec::H264(_)) && video.codec.reorders());
        assert_eq!((video.width, video.height, video.packets.len()), (64, 48, 25));
        assert!(video.packets[0].keyframe);
        // B-frames: presentation order is not decode order.
        let decode_times: Vec<f64> = video.packets.iter().map(|p| p.dts.unwrap()).collect();
        assert!(decode_times.windows(2).any(|w| w[1] < w[0]), "no reordering in {decode_times:?}");
        let mut in_decode_order = video.packets.clone();
        in_decode_order.sort_by(|a, b| a.dts.unwrap().total_cmp(&b.dts.unwrap()));
        let mut codec = Codec::new(&video.codec).unwrap();
        let mut pictures: Vec<(f64, VideoPicture)> = in_decode_order.iter().flat_map(|p| codec.decode_packet(p).unwrap()).collect();
        pictures.extend(codec.finish());
        let times: Vec<f64> = pictures.iter().map(|p| p.0).collect();
        let wanted: Vec<f64> = video.packets.iter().map(|p| p.pts).collect();
        assert_eq!(times.len(), 25);
        assert!(times.iter().zip(&wanted).all(|(a, b)| (a - b).abs() < 1e-4), "{times:?} vs {wanted:?}");
        let first = pictures[0].1.to_image();
        assert_eq!((first.width, first.height), (64, 48));
        // testsrc starts with a black bar and ends with a white one.
        let px = |x: usize, y: usize| &first.rgba[(y * 64 + x) * 4..][..3];
        assert!(px(2, 2).iter().all(|c| *c < 60), "{:?}", px(2, 2));
        assert!(px(61, 2).iter().all(|c| *c > 190), "{:?}", px(61, 2));

        // The decode thread does the same from a store in presentation order.
        let mut player = Player::new(video.codec.clone(), FrameStore::complete(video.packets.clone()));
        player.seek(0.0);
        let mut shown = Vec::new();
        let started = Instant::now();
        while !player.end_of_stream && started.elapsed() < Duration::from_secs(10) {
            if let Some(d) = player.poll(f64::NEG_INFINITY, true) {
                shown.push(d.pts);
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert!(player.failed.is_none(), "{:?}", player.failed);
        assert!(shown.windows(2).all(|w| w[1] > w[0]) && shown.len() == 25, "{shown:?}");

        let audio = media.audio.unwrap();
        assert!(matches!(audio.codec, AudioCodec::Aac(_)));
        assert_eq!((audio.rate, audio.channels), (44_100, 2));
        let mut d = AudioDecoder::new(&audio.codec).unwrap();
        let pcm: Vec<f32> = audio.packets.iter().flat_map(|p| d.decode(&p.data, 2)).collect();
        assert!(pcm.len() / 2 > 40_000, "{} frames", pcm.len() / 2);
        // 440 Hz: 2 zero crossings a period, over 0.5 s from 0.25 s in.
        let left: Vec<f32> = pcm.chunks_exact(2).skip(11_025).take(22_050).map(|f| f[0]).collect();
        let crossings = left.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count();
        assert!(crossings.abs_diff(440) <= 3, "{crossings} crossings");
        assert!(left.iter().any(|s| s.abs() > 0.05));
    }

    #[test]
    fn aac_same_rate_sbr_config_decodes_cleanly_like_aac_lc() {
        if !crate::sysdec::use_in_test() {
            return;
        }
        let media = demux(include_bytes!("../testdata/clip-h264-aac.mp4")).unwrap();
        let audio = media.audio.unwrap();
        let mut lc = AudioDecoder::new(&AudioCodec::Aac(Arc::new(vec![0x12, 0x10]))).unwrap();
        let mut sbr = AudioDecoder::new(&AudioCodec::Aac(Arc::new(vec![0x2A, 0x12, 0x08, 0x00]))).unwrap();
        let pcm_lc: Vec<f32> = audio.packets.iter().flat_map(|p| lc.decode(&p.data, 2)).collect();
        let pcm_sbr: Vec<f32> = audio.packets.iter().flat_map(|p| sbr.decode(&p.data, 2)).collect();
        assert_eq!(pcm_sbr, pcm_lc, "same-rate SBR config should decode identically to AAC-LC");
        let left: Vec<f32> = pcm_sbr.chunks_exact(2).skip(11_025).take(22_050).map(|f| f[0]).collect();
        let crossings = left.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count();
        assert!(crossings.abs_diff(440) <= 3, "{crossings} crossings (expected ~440 for 440 Hz tone)");
    }

    #[test]
    fn hw_vp9_and_vp8_decoders_work() {
        if !crate::sysdec::use_in_test() {
            return;
        }
        // VP9 fragmented MP4 through HW decoder (vp9_cuvid / qsv / v4l2, with software fallback if below HW min size).
        let vp9_media = demux(include_bytes!("../testdata/clip-vp9-opus-frag.mp4")).unwrap();
        let vp9_video = vp9_media.video.unwrap();
        assert!(matches!(vp9_video.codec, VideoCodec::Vp9));
        let mut vp9_codec = Codec::new(&vp9_video.codec).unwrap();
        let mut vp9_pics: Vec<(f64, VideoPicture)> = vp9_video.packets.iter().flat_map(|p| vp9_codec.decode_packet(p).unwrap()).collect();
        vp9_pics.extend(vp9_codec.finish());
        assert_eq!(vp9_pics.len(), vp9_video.packets.len());
        let vp9_img = vp9_pics[0].1.to_image();
        assert_eq!((vp9_img.width, vp9_img.height), (vp9_video.width, vp9_video.height));

        // VP8 WebM through HW decoder (vp8_cuvid / qsv / v4l2, with software fallback if needed).
        let vp8_media = demux(include_bytes!("../testdata/clip-vp8-opus.webm")).unwrap();
        let vp8_video = vp8_media.video.unwrap();
        assert!(matches!(vp8_video.codec, VideoCodec::Vp8));
        let mut vp8_codec = Codec::new(&vp8_video.codec).unwrap();
        let mut vp8_pics: Vec<(f64, VideoPicture)> = vp8_video.packets.iter().flat_map(|p| vp8_codec.decode_packet(p).unwrap()).collect();
        vp8_pics.extend(vp8_codec.finish());
        assert_eq!(vp8_pics.len(), vp8_video.packets.len());
        let vp8_img = vp8_pics[0].1.to_image();
        assert_eq!((vp8_img.width, vp8_img.height), (vp8_video.width, vp8_video.height));
    }

    /// The answers for H.264 and AAC follow what the system decodes.
    #[test]
    fn h264_and_aac_are_offered_only_with_a_system_decoder() {
        // Not offered to a test that has not asked for the system's decoders.
        assert_eq!(can_play_type("video/mp4; codecs=\"avc1.42E01E, mp4a.40.2\""), "");
        assert_eq!(can_play_type("video/mp4"), "");
        assert!(!crate::mse::type_supported("video/mp4; codecs=\"avc1.42E01E\"").is_some());
        let on = crate::sysdec::use_in_test();
        let (h264, aac) = (on, on);
        assert_eq!(can_play_type("video/mp4"), if h264 { "maybe" } else { "" });
        assert_eq!(crate::mse::type_supported("video/mp4; codecs=\"avc1.42E01E, mp4a.40.2\"").is_some(), on);
        assert_eq!(crate::mse::type_supported("audio/mp4; codecs=\"mp4a.40.2\"").is_some(), on);
        // H.264 goes to the system's decoder: up to 1080p at 60 frames a
        // second, where our own VP9 decoder stops at 480p and 30.
        let ok = |t: &str| crate::mse::type_supported(t).is_some();
        assert_eq!(ok("video/mp4;codecs=\"avc1.64002a\";width=\"1920\";height=\"1080\""), on);
        assert_eq!(ok("video/mp4; codecs=\"avc1.640020\"; width=1280; height=720; framerate=50"), on);
        assert!(!ok("video/mp4; codecs=\"avc1.640033\"; width=3840; height=2160"));
        assert!(!ok("video/mp4; codecs=\"avc1.640020\"; width=1280; height=720; framerate=120"));
        assert!(!ok("video/mp4; codecs=\"vp09.00.40.08\"; width=1920; height=1080"));
        assert!(ok("video/webm; codecs=\"vp9\"; width=640; height=360"));
        assert_eq!(can_play_type("video/mp4; codecs=\"avc1.42E01E, mp4a.40.2\""), if h264 && aac { "probably" } else { "" });
        assert_eq!(can_play_type("audio/mp4; codecs=\"mp4a.40.2\""), if aac { "probably" } else { "" });
        assert_eq!(h264_codec_string("avc1.64001F"), h264);
        // 10-bit and 4:4:4 H.264 profiles are rejected; AV1/HEVC follow system decoder availability.
        assert!(!h264_codec_string("avc1.6E0028") && !h264_codec_string("avc1.F4001F") && !h264_codec_string("avc1") && !h264_codec_string("hvc1.1.6.L93.B0"));
        assert_eq!(can_play_type("video/mp4; codecs=\"av01.0.05M.08\""), if crate::sysdec::supports_av1() { "probably" } else { "" });
        assert_eq!(can_play_type("video/mp4; codecs=\"hvc1.1.6.L93.B0\""), if crate::sysdec::supports_hevc() { "probably" } else { "" });
        assert!(!aac_codec_string("mp4a.40.34") && !aac_codec_string("mp4a.a5"));
    }

    #[test]
    fn hw_av1_and_hevc_decoders_work() {
        if !crate::sysdec::use_in_test() {
            return;
        }
        if crate::sysdec::supports_av1() {
            let dec = crate::sysdec::av1();
            assert!(dec.is_ok(), "AV1 decoder should open: {:?}", dec.err());
        }
        if crate::sysdec::supports_hevc() {
            // Generate a tiny 256x144 2-frame HEVC MP4 via ffmpeg if installed (meets NVDEC HEVC 144px min height!).
            if let Ok(out) = std::process::Command::new("ffmpeg")
                .args([
                    "-hide_banner", "-loglevel", "error",
                    "-f", "lavfi", "-i", "color=c=blue:s=256x144:d=0.08:r=25",
                    "-c:v", "libx265", "-pix_fmt", "yuv420p",
                    "-movflags", "+frag_keyframe+empty_moov",
                    "-f", "mp4", "pipe:1",
                ])
                .output()
                && out.status.success()
                && !out.stdout.is_empty()
            {
                let media = demux(&out.stdout).expect("demux HEVC MP4");
                let video = media.video.expect("HEVC video track");
                assert!(matches!(video.codec, VideoCodec::Hevc(_)));
                let mut codec = Codec::new(&video.codec).expect("open HW/SW HEVC decoder");
                let mut pics = Vec::new();
                for p in &video.packets {
                    pics.extend(codec.decode_packet(p).expect("decode HEVC packet"));
                }
                pics.extend(codec.finish());
                assert!(!pics.is_empty(), "HEVC decoder produced no frames");
                let img = pics[0].1.to_image();
                assert_eq!((img.width, img.height), (256, 144));
            }
        }
    }

    /// Ogg Opus plays as sound: packet times count up from the pre-skip,
    /// and the duration is what the last page says, less the pre-skip.
    #[test]
    fn demux_reads_ogg_opus() {
        let data = include_bytes!("../../slop_media/src/opus/testdata/silk_wb.opus");
        let media = demux(data).unwrap();
        assert!(media.video.is_none() && media.has_audio);
        let audio = media.audio.unwrap();
        let AudioCodec::Opus(head) = &audio.codec else { panic!("not opus") };
        assert_eq!((audio.rate, audio.channels), (48_000, u16::from(head.channels)));
        assert!((audio.packets[0].pts + f64::from(head.pre_skip) / 48_000.0).abs() < 1e-9);
        assert!(audio.packets.windows(2).all(|w| w[1].pts > w[0].pts));
        // All of it decodes, to about the duration (plus the pre-skip, less the padding at the end).
        let mut d = AudioDecoder::new(&audio.codec).unwrap();
        let samples: usize = audio.packets.iter().map(|p| d.decode(&p.data, usize::from(audio.channels)).len() / usize::from(audio.channels)).sum();
        let played = samples as f64 / 48_000.0 - f64::from(head.pre_skip) / 48_000.0 - audio.packets.last().unwrap().discard;
        assert!(media.duration > 0.1 && (played - media.duration).abs() < 0.001, "{played} vs {}", media.duration);
        // Not Ogg, WebM or MP4.
        assert_eq!(demux(b"RIFF....WAVE").unwrap_err().0, MEDIA_ERR_SRC_NOT_SUPPORTED);
    }

    #[test]
    fn multichannel_opus_decodes_in_wave_order() {
        // 0.5 s of 5.1 Opus (mapping family 1, 4 streams) from the
        // slop_media tests: one sine per channel, FL 440, FR 660, FC 880,
        // LFE 60, BL 1100, BR 1320 Hz.
        let packets = slop_media::ogg::read_packets(include_bytes!("../../slop_media/src/opus/testdata/surround51.opus"));
        let head = slop_media::opus::OpusHead::parse(&packets[0].data).unwrap();
        assert!(opus_playable(&head));
        let mut d = AudioDecoder::new(&AudioCodec::Opus(head)).unwrap();
        let pcm: Vec<f32> = packets.iter().skip(2).flat_map(|p| d.decode(&p.data, 6)).collect();
        // Zero crossings per channel over 0.2 s from 0.27 s (after the
        // noise burst on FC at 0.25 s): 2 per period.
        for (c, hz) in [440, 660, 880, 60, 1100, 1320].into_iter().enumerate() {
            let s: Vec<f32> = pcm.chunks_exact(6).skip(13_000).take(9_600).map(|f| f[c]).collect();
            let crossings = s.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count();
            let want = hz * 2 / 5;
            assert!(crossings.abs_diff(want) <= 2, "channel {c}: {crossings} crossings, want {want}");
        }
        // Family 255 (no channel order) is not played.
        let mut h = b"OpusHead".to_vec();
        h.extend_from_slice(&[1, 3, 0, 0, 0x80, 0xBB, 0, 0, 0, 0, 255, 1, 0, 0, 0, 0]);
        assert!(!opus_playable(&slop_media::opus::OpusHead::parse(&h).unwrap()));
    }

    #[test]
    fn channel_order_and_codec_headers() {
        let mut s = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0];
        // Vorbis 5.1: FL FC FR RL RR LFE -> WAVE: FL FR FC LFE BL BR.
        reorder_channels(&mut s, 6);
        assert_eq!(s, [1.0, 3.0, 2.0, 6.0, 4.0, 5.0]);
        let mut stereo = [1.0, 2.0];
        reorder_channels(&mut stereo, 2);
        assert_eq!(stereo, [1.0, 2.0]);
        // Xiph-laced Vorbis headers: sizes 300 (255 + 45) and 2.
        let mut private = vec![2, 255, 45, 2];
        private.extend(std::iter::repeat_n(7u8, 300));
        private.extend([8, 8, 9, 9, 9]);
        let [a, b, c] = split_xiph_headers(&private).unwrap();
        assert_eq!((a.len(), b, c), (300, vec![8, 8], vec![9, 9, 9]));
        assert!(split_xiph_headers(&[2, 200, 1, 0]).is_none());
        // dOps: version 0, 2 channels, pre-skip 312, 48 kHz, gain 0, family 0.
        let head = opus_head_from_dops(&[0, 2, 0x01, 0x38, 0, 0, 0xBB, 0x80, 0, 0, 0]).unwrap();
        assert_eq!((head.channels, head.pre_skip, head.input_sample_rate, head.mapping_family), (2, 312, 48_000, 0));
    }

    #[test]
    fn audio_element_plays_through_the_output_and_follows_its_clock() {
        let mut e = element(AUDIO_OPUS, false);
        let attrs = Attrs::default();
        // An <audio>: nothing to show, ready at once, the output opened.
        assert_eq!(e.ready_state, HAVE_ENOUGH_DATA);
        assert!(e.sound().is_some());
        assert!(!e.sound().unwrap().output().is_playing());
        e.play(Instant::now());
        e.tick(Instant::now(), attrs);
        assert!(e.sound().unwrap().output().is_playing());
        // Decoded ahead, but only about AUDIO_QUEUE_SECONDS (back-pressure).
        wait_for("the queue to fill", || queued(&e) as f64 >= AUDIO_QUEUE_SECONDS * RATE);
        std::thread::sleep(Duration::from_millis(30));
        assert!((queued(&e) as f64) < (AUDIO_QUEUE_SECONDS + 0.05) * RATE, "{}", queued(&e));
        // The clock is the sound heard: wall time alone does not move it.
        assert_eq!(e.current_time(Instant::now()), 0.0);
        pump(&mut e, 4800);
        assert!((e.current_time(Instant::now()) - 0.1).abs() < 1e-6, "{}", e.current_time(Instant::now()));

        // Pause holds the position; the output stops consuming.
        e.pause(Instant::now());
        e.tick(Instant::now(), attrs);
        assert!(!e.sound().unwrap().output().is_playing());
        e.sound().unwrap().output().pump(4800);
        std::thread::sleep(Duration::from_millis(20));
        assert!((e.current_time(Instant::now()) - 0.1).abs() < 1e-6);

        // A seek flushes the output and decodes again from the target:
        // what is queued afterwards is exactly the rest of the track.
        e.seek(0.5, Instant::now());
        assert_eq!(e.current_time(Instant::now()), 0.5);
        e.tick(Instant::now(), attrs);
        assert!(e.events.ends_with(&["seeking", "timeupdate", "seeked"]), "{:?}", e.events);
        wait_for("the rest of the track", || queued(&e) >= 23_900);
        std::thread::sleep(Duration::from_millis(30));
        assert!((23_900..=24_100).contains(&queued(&e)), "{} frames after 0.5 s", queued(&e));

        // Play to the end: `ended` fires once the sound has played out.
        e.events.clear();
        e.play(Instant::now());
        e.tick(Instant::now(), attrs);
        pump(&mut e, 12_000);
        e.tick(Instant::now(), attrs);
        assert!((e.current_time(Instant::now()) - 0.75).abs() < 1e-6);
        let until = Instant::now() + Duration::from_secs(5);
        while !e.ended {
            assert!(Instant::now() < until, "never ended: {:?}", e.events);
            // Silence once the queue is empty, so the output sees the end.
            e.sound().unwrap().output().pump(960);
            std::thread::sleep(Duration::from_millis(2));
            e.tick(Instant::now(), attrs);
        }
        assert!(e.events.ends_with(&["timeupdate", "pause", "ended"]), "{:?}", e.events);
        assert!(e.paused);
        assert_eq!(e.current_time(Instant::now()), e.duration);
        assert!(!e.sound().unwrap().output().is_playing());
    }

    #[test]
    fn whole_track_is_pushed_without_pre_skip_or_padding() {
        let mut e = element(AUDIO_OPUS, false);
        e.play(Instant::now());
        e.tick(Instant::now(), Attrs::default());
        // 1 s at 48 kHz: the 312 pre-skip samples and the last packet's
        // padding are dropped.
        pump(&mut e, 40_000);
        wait_for("the whole track", || pushed(&e) >= 48_000);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(pushed(&e), 48_000);
    }

    #[test]
    fn video_follows_the_sound_and_ends_after_it() {
        let mut e = element(CLIP_OPUS, true);
        let attrs = Attrs::default();
        // The `muted` attribute mutes the output; volume reaches it too.
        assert!(e.sound().unwrap().output().muted());
        e.set_volume(0.25, false);
        assert!(!e.sound().unwrap().output().muted());
        assert_eq!(e.sound().unwrap().output().volume(), 0.25);
        assert_eq!(e.events.last(), Some(&"volumechange"));
        e.play(Instant::now());
        wait_for("the first frame", || {
            e.tick(Instant::now(), attrs);
            e.ready_state == HAVE_ENOUGH_DATA
        });
        e.tick(Instant::now(), attrs);
        assert!(e.clock.running());
        pump(&mut e, 16_800);
        wait_for("frames up to 0.35 s", || {
            e.tick(Instant::now(), attrs);
            next_due(&e).is_some_and(|d| d > 0.35)
        });
        // Frames up to 0.3 s have been shown; 0.4 s is next, as the sound
        // has only reached 0.35 s however long the wall clock runs.
        std::thread::sleep(Duration::from_millis(60));
        e.tick(Instant::now(), attrs);
        assert!((e.current_time(Instant::now()) - 0.35).abs() < 1e-6);
        assert_eq!(next_due(&e).map(|d| (d * 10.0).round()), Some(4.0));

        // playbackRate 2: the sound plays on, time-stretched, and still
        // drives the clock, so the video plays at twice the speed too:
        // 0.1 s heard is 0.2 s of media.
        e.set_rate(2.0, Instant::now());
        assert!(e.sound().unwrap().output().is_playing());
        assert!((e.current_time(Instant::now()) - 0.35).abs() < 1e-6);
        std::thread::sleep(Duration::from_millis(30));
        assert!((e.current_time(Instant::now()) - 0.35).abs() < 1e-6, "the wall clock does not move it");
        pump(&mut e, 4800);
        assert!((e.current_time(Instant::now()) - 0.55).abs() < 1e-6, "{}", e.current_time(Instant::now()));
        wait_for("frames up to 0.55 s", || {
            e.tick(Instant::now(), attrs);
            next_due(&e).is_some_and(|d| d > 0.55)
        });
        assert_eq!(next_due(&e).map(|d| (d * 10.0).round()), Some(6.0));

        // Outside 0.25..4 the sound is muted (paused) and the wall clock
        // runs at the rate; back at 1, the sound takes over again.
        e.set_rate(8.0, Instant::now());
        assert!(!e.sound().unwrap().output().is_playing());
        std::thread::sleep(Duration::from_millis(20));
        let t = e.current_time(Instant::now());
        assert!(t > 0.6, "{t}");
        e.set_rate(1.0, Instant::now());
        assert!(e.sound().unwrap().output().is_playing());
        assert!((e.current_time(Instant::now()) - t).abs() < 0.05);

        // The sound (1 s) ends before the video (2 s): the clock carries on
        // on the wall clock and the element ends at 2 s.
        let until = Instant::now() + Duration::from_secs(6);
        while !e.ended {
            assert!(Instant::now() < until, "never ended at {}: {:?}", e.current_time(Instant::now()), e.events);
            // Silence once the queue is empty, so the output sees the end.
            e.sound().unwrap().output().pump(960);
            std::thread::sleep(Duration::from_millis(2));
            e.tick(Instant::now(), attrs);
        }
        assert!((e.duration - 2.0).abs() < 0.02);
        assert!(e.events.ends_with(&["ended"]));
    }

    // ----- playbackRate -----------------------------------------------------------------------

    /// [`pump`], returning the first device channel of what was played.
    fn pump_capture(e: &mut Element, frames: usize) -> Vec<f32> {
        let mut out = Vec::new();
        let mut left = frames;
        while left > 0 {
            let n = left.min(960);
            wait_for("decoded sound", || queued(e) >= n);
            let output = e.sound().unwrap().output();
            let channels = usize::from(output.device().channels);
            out.extend(output.pump_samples(n).chunks_exact(channels).map(|f| f[0]));
            left -= n;
        }
        out
    }

    /// Frequency of `x` (at [`RATE`]) by its upward zero crossings,
    /// interpolated between samples.
    fn frequency(x: &[f32]) -> f64 {
        let (mut first, mut last, mut count) = (None, 0.0, 0usize);
        for i in 1..x.len() {
            let (a, b) = (x[i - 1], x[i]);
            if a < 0.0 && b >= 0.0 {
                let t = (i - 1) as f64 + f64::from(-a / (b - a));
                if first.is_none() {
                    first = Some(t);
                } else {
                    count += 1;
                }
                last = t;
            }
        }
        RATE * count as f64 / (last - first.unwrap_or(0.0))
    }

    /// The current time, read now.
    fn now_time(e: &Element) -> f64 {
        e.current_time(Instant::now())
    }

    /// Play the rest of the sound until `ended` (silence once the queue is
    /// empty, so the output sees the end) and count the frames of sound
    /// heard on the way.
    fn play_out(e: &mut Element) -> usize {
        let mut frames = 0;
        let until = Instant::now() + Duration::from_secs(5);
        while !e.ended {
            assert!(Instant::now() < until, "never ended at {}: {:?}", now_time(e), e.events);
            let n = queued(e).min(480);
            e.sound().unwrap().output().pump(if n == 0 { 480 } else { n });
            frames += n;
            std::thread::sleep(Duration::from_millis(1));
            e.tick(Instant::now(), Attrs::default());
        }
        frames
    }

    #[test]
    fn rate_two_plays_the_sound_twice_as_fast_at_the_same_pitch() {
        let mut e = element(AUDIO_OPUS, false);
        e.set_rate(2.0, Instant::now());
        assert_eq!(e.events.last(), Some(&"ratechange"));
        e.play(Instant::now());
        e.tick(Instant::now(), Attrs::default());
        assert!(e.sound().unwrap().output().is_playing());
        // 0.25 s heard is 0.5 s of media.
        let heard = pump_capture(&mut e, 12_000);
        assert!((now_time(&e) - 0.5).abs() < 1e-6, "{}", now_time(&e));
        let f = frequency(&heard[2400..]);
        assert!((f - 440.0).abs() < 440.0 * 0.01, "{f} Hz");
        // `ended` once the whole second has been heard: 0.5 s of output.
        let rest = play_out(&mut e);
        let total = 12_000 + rest;
        let want = e.duration * RATE / 2.0;
        assert!((total as f64 - want).abs() < 1000.0, "ended after {total} frames heard, want {want}");
        assert!(e.events.ends_with(&["timeupdate", "pause", "ended"]), "{:?}", e.events);
        assert_eq!(now_time(&e), e.duration);
    }

    #[test]
    fn rate_half_plays_the_sound_half_as_fast_at_the_same_pitch() {
        let mut e = element(AUDIO_OPUS, false);
        e.set_rate(0.5, Instant::now());
        e.play(Instant::now());
        e.tick(Instant::now(), Attrs::default());
        // 0.4 s heard is 0.2 s of media.
        let heard = pump_capture(&mut e, 19_200);
        assert!((now_time(&e) - 0.2).abs() < 1e-6, "{}", now_time(&e));
        let f = frequency(&heard[2400..]);
        assert!((f - 440.0).abs() < 440.0 * 0.01, "{f} Hz");
        assert!(e.sound().unwrap().output().underrun_frames() == 0);
    }

    #[test]
    fn without_preserves_pitch_the_sound_is_resampled() {
        let mut e = element(AUDIO_OPUS, false);
        e.set_preserves_pitch(false, Instant::now());
        e.set_rate(2.0, Instant::now());
        e.play(Instant::now());
        e.tick(Instant::now(), Attrs::default());
        let heard = pump_capture(&mut e, 12_000);
        assert!((now_time(&e) - 0.5).abs() < 1e-6, "{}", now_time(&e));
        let f = frequency(&heard[2400..]);
        assert!((f - 880.0).abs() < 880.0 * 0.01, "{f} Hz: the pitch goes up an octave");
        // Back to preserving the pitch, mid-stream: 440 Hz again, at the
        // same position.
        e.set_preserves_pitch(true, Instant::now());
        assert!((now_time(&e) - 0.5).abs() < 1e-6, "{}", now_time(&e));
        let heard = pump_capture(&mut e, 9600);
        assert!((now_time(&e) - 0.9).abs() < 1e-6, "{}", now_time(&e));
        let f = frequency(&heard[2400..]);
        assert!((f - 440.0).abs() < 440.0 * 0.01, "{f} Hz");
    }

    #[test]
    fn rate_changes_keep_the_position_continuous_and_seeks_land() {
        let mut e = element(AUDIO_OPUS, false);
        e.play(Instant::now());
        e.tick(Instant::now(), Attrs::default());
        pump(&mut e, 4800);
        assert!((now_time(&e) - 0.1).abs() < 1e-6);
        // Faster: no jump, then twice the media per frame heard.
        e.set_rate(2.0, Instant::now());
        assert!((now_time(&e) - 0.1).abs() < 1e-6, "{}", now_time(&e));
        e.tick(Instant::now(), Attrs::default());
        let heard = pump_capture(&mut e, 4800);
        assert!((now_time(&e) - 0.3).abs() < 1e-6, "{}", now_time(&e));
        assert!((frequency(&heard[960..]) - 440.0).abs() < 440.0 * 0.01);
        // Slower: no jump, then half.
        e.set_rate(0.5, Instant::now());
        assert!((now_time(&e) - 0.3).abs() < 1e-6, "{}", now_time(&e));
        pump(&mut e, 4800);
        assert!((now_time(&e) - 0.35).abs() < 1e-6, "{}", now_time(&e));
        // A seek after the rate change lands on the target and goes on at
        // the rate.
        e.seek(0.6, Instant::now());
        assert_eq!(now_time(&e), 0.6);
        e.tick(Instant::now(), Attrs::default());
        assert!(e.events.ends_with(&["seeking", "timeupdate", "seeked"]), "{:?}", e.events);
        pump(&mut e, 4800);
        assert!((now_time(&e) - 0.65).abs() < 1e-6, "{}", now_time(&e));
        // What is left (0.35 s of media) plays as 0.7 s, then ends.
        let rest = play_out(&mut e);
        let want = (e.duration - 0.65) * RATE * 2.0;
        assert!((rest as f64 - want).abs() < 1000.0, "ended after {rest} more frames, want {want}");
        assert!(e.ended);
    }

    #[test]
    fn audio_start_and_loop_handle_disjoint_mse_ranges_and_gaps() {
        let track = demux(AUDIO_OPUS).unwrap().audio.unwrap();
        let info = track.info();
        let store = FrameStore::new();
        // Range 1: [0 .. 1 s]
        for (i, p) in track.packets.iter().enumerate() {
            let next_pts = track.packets.get(i + 1).map_or(p.pts + 0.02, |n| n.pts);
            store.insert(p.clone(), next_pts);
        }
        // Range 2: [140 .. 141 s] (139 s gap, as after an HLS/MSE seek)
        for (i, p) in track.packets.iter().enumerate() {
            let mut shifted = p.clone();
            shifted.pts += 140.0;
            shifted.dts = shifted.dts.map(|d| d + 140.0);
            let next_pts = track.packets.get(i + 1).map_or(shifted.pts + 0.02, |n| n.pts + 140.0);
            store.insert(shifted, next_pts);
        }
        store.set_ended(true);

        // Seeking within `pre_roll` of Range 2's start must stay in Range 2,
        // never stepping back into Range 1 across the 139 s gap.
        let cursor = store.audio_start(140.02, info.pre_roll);
        let Next::Frame(_, first) = store.next(cursor) else { panic!("expected frame in range 2") };
        assert!(first.pts >= 139.9, "audio_start stepped back across gap to pts={}", first.pts);

        // Seeking slightly before Range 2 (within MSE_GAP) also lands in Range 2.
        let cursor_before = store.audio_start(139.8, info.pre_roll);
        let Next::Frame(_, first_before) = store.next(cursor_before) else { panic!("expected frame in range 2") };
        assert!(first_before.pts >= 139.9, "audio_start stepped back across gap to pts={}", first_before.pts);

        // Decoding from 140.02 produces audible 440 Hz PCM immediately (not 139 s of skipped silence).
        let sound = Sound::start(info.clone(), store, 140.02, 1.0, true, manual).unwrap();
        sound.output().play();
        wait_for("decoded audio in range 2", || sound.output().queued_frames() >= 12_000);
        let samples = sound.output().pump_samples(12_000);
        let peak = samples.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!(peak > 0.05, "expected audible PCM after seek near range boundary, got peak={peak}");

        // Playback across a 120 ms HLS segment gap inserts silence and keeps audio audible afterwards.
        let gap_store = FrameStore::new();
        for (i, p) in track.packets.iter().take(15).enumerate() {
            let next_pts = track.packets.get(i + 1).map_or(p.pts + 0.02, |n| n.pts);
            gap_store.insert(p.clone(), next_pts);
        }
        let split_at = track.packets[14].pts + 0.02;
        let gap_shift = 0.12;
        for (i, p) in track.packets.iter().skip(15).take(25).enumerate() {
            let mut shifted = p.clone();
            shifted.pts += gap_shift;
            let next_pts = track.packets.get(15 + i + 1).map_or(shifted.pts + 0.02, |n| n.pts + gap_shift);
            gap_store.insert(shifted, next_pts);
        }
        gap_store.set_ended(true);
        assert!(split_at > 0.2);

        let gap_sound = Sound::start(info, gap_store, 0.0, 1.0, true, manual).unwrap();
        gap_sound.output().play();
        wait_for("decoded audio across gap", || gap_sound.output().queued_frames() >= 28_000);
        let samples = gap_sound.output().pump_samples(28_000);
        // Samples well past the gap (0.5 s .. 0.58 s) must still be audible.
        let after_gap = &samples[24_000 * 2..28_000 * 2];
        let peak_after = after_gap.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!(peak_after > 0.05, "expected audible PCM after 120 ms segment gap, got peak={peak_after}");
    }

    #[test]
    fn mse_opens_late_audio_source_buffer_after_metadata() {
        let (vid_init, vid_clusters) = crate::mse::tests::split_webm(include_bytes!("../testdata/clip-vp8.webm"));
        let (a_init, a_clusters) = crate::mse::tests::split_webm(AUDIO_OPUS);
        let ms = Rc::new(RefCell::new(MediaSource::default()));
        let mut e = Element::new(false);
        e.audio_opener = manual;
        e.load(Some(Ok(Source::MediaSource(ms.clone(), "blob:test".into()))), Arc::new(Client::new()), None);

        // First attach only a video-only SourceBuffer and reach HAVE_METADATA.
        {
            let mut m = ms.borrow_mut();
            m.add_source_buffer(1, crate::mse::Container::WebM).unwrap();
            m.with_buffer(1, |b| b.queue(vid_init)).unwrap().unwrap();
            m.append(1).unwrap();
            m.with_buffer(1, |b| b.queue(vid_clusters[0].clone())).unwrap().unwrap();
            m.append(1).unwrap();
        }
        let now = Instant::now();
        e.tick(now, Attrs::default());
        assert!(e.ready_state >= HAVE_METADATA);
        assert!(e.sound().is_none(), "video-only init should not open sound yet");

        // Now add the audio SourceBuffer after HAVE_METADATA was already reached.
        {
            let mut m = ms.borrow_mut();
            m.add_source_buffer(2, crate::mse::Container::WebM).unwrap();
            m.with_buffer(2, |b| b.queue(a_init)).unwrap().unwrap();
            m.append(2).unwrap();
            for c in a_clusters {
                m.with_buffer(2, |b| b.queue(c)).unwrap().unwrap();
                m.append(2).unwrap();
            }
        }
        e.tick(Instant::now(), Attrs::default());
        assert!(e.sound().is_some(), "late audio SourceBuffer must open Sound");
        e.play(Instant::now());
        wait_for("late audio playing", || {
            e.tick(Instant::now(), Attrs::default());
            e.sound().unwrap().output().is_playing()
        });
        wait_for("late audio decoded", || queued(&e) >= 4800);
        let samples = e.sound().unwrap().output().pump_samples(4800);
        assert!(!samples.is_empty());
        let peak = samples.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!(peak > 0.05, "late audio track should produce audible PCM, peak={peak}");
    }

    #[test]
    fn mse_seek_to_unbuffered_position_holds_video_without_dropping_old_frames() {
        let (vid_init, vid_clusters) = crate::mse::tests::split_webm(include_bytes!("../testdata/clip-vp8.webm"));
        let ms = Rc::new(RefCell::new(MediaSource::default()));
        let mut e = Element::new(false);
        e.load(Some(Ok(Source::MediaSource(ms.clone(), "blob:test".into()))), Arc::new(Client::new()), None);
        {
            let mut m = ms.borrow_mut();
            m.add_source_buffer(1, crate::mse::Container::WebM).unwrap();
            m.with_buffer(1, |b| b.queue(vid_init)).unwrap().unwrap();
            m.append(1).unwrap();
            for c in &vid_clusters {
                m.with_buffer(1, |b| b.queue(c.clone())).unwrap().unwrap();
                m.append(1).unwrap();
            }
            m.set_duration(600.0).unwrap();
        }
        let t0 = Instant::now();
        e.tick(t0, Attrs::default());
        wait_for("first MSE frame", || {
            e.tick(Instant::now(), Attrs::default());
            e.ready_state >= HAVE_CURRENT_DATA && e.has_frame()
        });
        e.play(Instant::now());
        e.tick(Instant::now(), Attrs::default());
        let before = e.playback_quality();

        // Seek far past the buffered range: the presenter must hold instead of
        // burning through and dropping all frames still buffered near t=0.
        e.seek(300.0, Instant::now());
        for _ in 0..8 {
            std::thread::sleep(Duration::from_millis(10));
            e.tick(Instant::now(), Attrs::default());
        }
        assert_eq!(e.ready_state, HAVE_METADATA);
        assert!(e.seeking);
        let during = e.playback_quality();
        assert_eq!(during.0, before.0, "seeking to an unbuffered MSE position should not consume old frames");
        assert_eq!(during.1, before.1, "seeking to an unbuffered MSE position should not drop old frames");

        // Seeking back into the buffered range must release the hold and finish seeking.
        e.seek(0.0, Instant::now());
        wait_for("seek back completes", || {
            e.tick(Instant::now(), Attrs::default());
            !e.seeking && e.ready_state >= HAVE_CURRENT_DATA
        });
    }

    #[test]
    fn speed_maps_output_frames_back_to_input() {
        for (rate, pitch) in [(1.0, true), (2.0, true), (0.5, true), (1.5, false), (9.0, true)] {
            let mut s = Speed::new(48_000, 2, rate, pitch);
            let input = vec![0.25f32; 2 * 48_000];
            let mut out = Vec::new();
            s.push_into(&input, &mut out);
            s.finish_into(&mut out);
            let used = rate.clamp(MIN_AUDIBLE_RATE, MAX_AUDIBLE_RATE);
            let frames = out.len() / 2;
            assert!((frames as f64 - 48_000.0 / used).abs() < 64.0, "rate {rate}: {frames} frames");
            // The map is exact at one rate, and still holds after the end.
            assert!((s.input_position_at(frames as f64) - frames as f64 * used).abs() < 1e-6 * frames as f64 + 0.01);
            assert!((s.input_position_at(100.5) - 100.5 * used).abs() < 1e-9);
        }
    }

    #[test]
    fn autoplay_policy_rules() {
        let prev = autoplay_policy();
        set_autoplay_policy(AutoplayPolicy::BlockUnmuted);
        assert!(!autoplay_allowed(false, 1.0));
        assert!(autoplay_allowed(true, 1.0));
        assert!(autoplay_allowed(false, 0.0));
        set_autoplay_policy(AutoplayPolicy::BlockAll);
        assert!(!autoplay_allowed(false, 1.0));
        assert!(!autoplay_allowed(true, 0.0));
        set_autoplay_policy(AutoplayPolicy::Allow);
        assert!(autoplay_allowed(false, 1.0));
        set_autoplay_policy(prev);
    }

    #[test]
    fn mse_future_segment_replacement_does_not_stall_or_flush_audio() {
        let (vid_init, vid_clusters) = crate::mse::tests::split_webm(include_bytes!("../testdata/clip-vp8.webm"));
        let (a_init, a_clusters) = crate::mse::tests::split_webm(AUDIO_OPUS);
        let ms = Rc::new(RefCell::new(MediaSource::default()));
        let mut e = Element::new(false);
        e.audio_opener = manual;
        e.load(Some(Ok(Source::MediaSource(ms.clone(), "blob:test".into()))), Arc::new(Client::new()), None);

        {
            let mut m = ms.borrow_mut();
            m.add_source_buffer(1, crate::mse::Container::WebM).unwrap();
            m.with_buffer(1, |b| b.queue(vid_init.clone())).unwrap().unwrap();
            m.append(1).unwrap();
            for offset in [0.0, 2.0, 4.0] {
                m.with_buffer(1, |b| b.set_timestamp_offset(offset)).unwrap();
                for c in &vid_clusters {
                    m.with_buffer(1, |b| b.queue(c.clone())).unwrap().unwrap();
                    m.append(1).unwrap();
                }
            }
            m.add_source_buffer(2, crate::mse::Container::WebM).unwrap();
            m.with_buffer(2, |b| b.queue(a_init)).unwrap().unwrap();
            m.append(2).unwrap();
            for offset in [0.0, 1.0, 2.0, 3.0, 4.0] {
                m.with_buffer(2, |b| b.set_timestamp_offset(offset)).unwrap();
                for c in &a_clusters {
                    m.with_buffer(2, |b| b.queue(c.clone())).unwrap().unwrap();
                    m.append(2).unwrap();
                }
            }
        }
        e.play(Instant::now());
        wait_for("MSE playing with audio", || {
            e.tick(Instant::now(), Attrs::default());
            e.ready_state == HAVE_ENOUGH_DATA && e.has_frame() && e.sound().is_some_and(|s| s.output().is_playing())
        });
        e.events.clear();

        // Replace future video segments (4.0..6.0 s) well ahead of playback near t=0:
        // must NOT drop readyState, pause audio, or queue a waiting/seeking stall.
        {
            let mut m = ms.borrow_mut();
            m.remove(1, 4.0, 6.0);
            m.with_buffer(1, |b| b.set_timestamp_offset(4.0)).unwrap();
            m.with_buffer(1, |b| b.queue(vid_init)).unwrap().unwrap();
            m.append(1).unwrap();
            for c in &vid_clusters {
                m.with_buffer(1, |b| b.queue(c.clone())).unwrap().unwrap();
                m.append(1).unwrap();
            }
        }
        e.tick(Instant::now(), Attrs::default());
        assert_eq!(e.ready_state, HAVE_ENOUGH_DATA, "future replacement must not drop readyState");
        assert!(e.mse_pending.is_none(), "future replacement must not set mse_pending");
        assert!(e.sound().unwrap().output().is_playing(), "future video replacement must not pause audio");
        assert!(!e.events.contains(&"waiting"), "unexpected waiting event: {:?}", e.events);
    }

    #[test]
    fn mse_midstream_codec_switch_keeps_earlier_frames_and_switches_at_boundary() {
        let (vp8_init, vp8_clusters) = crate::mse::tests::split_webm(crate::mse::tests::CLIP_OPUS);
        let ms = Rc::new(RefCell::new(MediaSource::default()));
        let mut e = Element::new(false);
        e.audio_opener = manual;
        e.load(Some(Ok(Source::MediaSource(ms.clone(), "blob:test".into()))), Arc::new(Client::new()), None);

        // Append VP8 covering 0..2 s.
        {
            let mut m = ms.borrow_mut();
            m.add_source_buffer(1, crate::mse::Container::WebM).unwrap();
            m.with_buffer(1, |b| b.queue(vp8_init)).unwrap().unwrap();
            m.append(1).unwrap();
            for c in &vp8_clusters {
                m.with_buffer(1, |b| b.queue(c.clone())).unwrap().unwrap();
                m.append(1).unwrap();
            }
        }
        wait_for("initial VP8 frame", || {
            e.tick(Instant::now(), Attrs::default());
            e.ready_state >= HAVE_CURRENT_DATA && e.has_frame()
        });

        // While playback is still at t=0 (inside the VP8 range), switch the SourceBuffer
        // to MP4 VP9 and append a VP9 segment starting at t=2.0 s.
        {
            let mut m = ms.borrow_mut();
            m.with_buffer(1, |b| {
                b.change_type(crate::mse::Container::Mp4);
                b.set_timestamp_offset(2.0);
                b.queue(crate::mse::tests::FRAG_MP4.to_vec()).unwrap();
            })
            .unwrap();
            m.append(1).unwrap();
            m.end_of_stream(None);
        }
        e.tick(Instant::now(), Attrs::default());
        assert!(e.error.is_none(), "appending new codec ahead must not error: {:?}", e.error);

        // Seeking within the earlier VP8 segment must still decode VP8 cleanly.
        e.seek(0.2, Instant::now());
        wait_for("seek in VP8 range", || {
            e.tick(Instant::now(), Attrs::default());
            !e.seeking && e.has_frame()
        });
        assert!(e.error.is_none(), "VP8 decode after future codec switch failed: {:?}", e.error);

        // Seeking forward into the VP9 segment must switch decoders and decode VP9 cleanly.
        e.seek(2.2, Instant::now());
        wait_for("seek in VP9 range", || {
            e.tick(Instant::now(), Attrs::default());
            !e.seeking && e.has_frame()
        });
        assert!(e.error.is_none(), "VP9 decode after codec switch failed: {:?}", e.error);

        // Seeking back into the VP8 segment must switch back cleanly.
        e.seek(0.1, Instant::now());
        wait_for("seek back to VP8 range", || {
            e.tick(Instant::now(), Attrs::default());
            !e.seeking && e.has_frame()
        });
        assert!(e.error.is_none(), "seeking back to VP8 range failed: {:?}", e.error);
    }
}
