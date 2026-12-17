//! WebM / Matroska demuxer.
//!
//! WebM is a subset of Matroska (RFC 9559), which is itself built on EBML
//! (RFC 8794), a binary XML-like format of nested elements, each written as
//! `ID, size, payload`. This module turns such a byte stream into:
//!
//! * the EBML header's DocType (`"webm"` or `"matroska"`),
//! * [`SegmentInfo`] (TimestampScale, Duration),
//! * the [`Track`] list (codec ID and private data, video size, audio rate
//!   and channel count),
//! * the [`CuePoint`] seek index, and
//! * a stream of [`Frame`]s: `{track, timestamp_ns, keyframe, data}`, with
//!   laced blocks (Xiph, EBML and fixed-size lacing) split into frames.
//!
//! Matroska calls the per-cluster and per-block times "Timestamp"; older
//! documents and the element names in libwebm say "Timecode". They are the
//! same thing.
//!
//! # Streaming
//!
//! [`Demuxer`] is incremental: feed it byte chunks of any size with
//! [`Demuxer::push`] and pull frames out with [`Demuxer::next_frame`]. This
//! is what Media Source Extensions need: a `SourceBuffer` receives an
//! initialisation segment (EBML header, Segment, Info, Tracks) and then media
//! segments (Clusters) in separate `appendBuffer` calls, often with
//! unknown-size Segment and Cluster elements (RFC 8794 Section 6.2) because
//! the muxer is producing a live stream.
//!
//! Only the elements we need are buffered whole (Info, Tracks, Cues, and one
//! block at a time). Everything else (SeekHead, Tags, Attachments, Void,
//! unknown IDs) is skipped as it streams past without being held in memory.
//! Segment and Cluster are entered rather than buffered, so a Cluster of any
//! size costs only one block of memory.
//!
//! [`parse`] is the convenience wrapper for a complete file.
//!
//! # Not handled (yet)
//!
//! * ContentEncodings (header stripping, zlib compression, encryption): the
//!   track is flagged with [`Track::content_encoded`] and frames are passed
//!   through untouched.
//! * BlockAdditions, EncryptedBlock, Chapters, Tags and Attachments are
//!   skipped.
//! * SeekHead is skipped; seeking uses Cues (cluster offsets are relative to
//!   [`Demuxer::segment_data_offset`]).
//! * TrackTimestampScale (deprecated) is ignored, as browsers do.

mod block;
mod ebml;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::fmt;

use block::{FLAG_DISCARDABLE, FLAG_INVISIBLE, FLAG_KEYFRAME, parse_block};
use ebml::{Children, float, read_id, read_size, sint, string, uint};

/// Element IDs used by the demuxer, with the marker bit kept as is the
/// convention (RFC 8794 Section 5; values from RFC 9559 Section 5.1 and the
/// EBML header IDs from RFC 8794 Section 11.2).
mod id {
    // EBML header (RFC 8794 Section 11.2).
    pub const EBML: u32 = 0x1A45_DFA3;
    pub const EBML_READ_VERSION: u32 = 0x42F7;
    pub const DOC_TYPE: u32 = 0x4282;
    pub const DOC_TYPE_VERSION: u32 = 0x4287;
    pub const DOC_TYPE_READ_VERSION: u32 = 0x4285;
    // Global elements (RFC 8794 Section 11.3).
    pub const VOID: u32 = 0xEC;
    pub const CRC32: u32 = 0xBF;
    // Segment and its top-level children.
    pub const SEGMENT: u32 = 0x1853_8067;
    pub const SEEK_HEAD: u32 = 0x114D_9B74;
    pub const INFO: u32 = 0x1549_A966;
    pub const TRACKS: u32 = 0x1654_AE6B;
    pub const CLUSTER: u32 = 0x1F43_B675;
    pub const CUES: u32 = 0x1C53_BB6B;
    pub const ATTACHMENTS: u32 = 0x1941_A469;
    pub const CHAPTERS: u32 = 0x1043_A770;
    pub const TAGS: u32 = 0x1254_C367;
    // Info.
    pub const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
    pub const DURATION: u32 = 0x4489;
    pub const TITLE: u32 = 0x7BA9;
    pub const MUXING_APP: u32 = 0x4D80;
    pub const WRITING_APP: u32 = 0x5741;
    // Tracks.
    pub const TRACK_ENTRY: u32 = 0xAE;
    pub const TRACK_NUMBER: u32 = 0xD7;
    pub const TRACK_UID: u32 = 0x73C5;
    pub const TRACK_TYPE: u32 = 0x83;
    pub const FLAG_ENABLED: u32 = 0xB9;
    pub const FLAG_DEFAULT: u32 = 0x88;
    pub const DEFAULT_DURATION: u32 = 0x23_E383;
    pub const NAME: u32 = 0x536E;
    pub const LANGUAGE: u32 = 0x22_B59C;
    pub const CODEC_ID: u32 = 0x86;
    pub const CODEC_PRIVATE: u32 = 0x63A2;
    pub const CODEC_DELAY: u32 = 0x56AA;
    pub const SEEK_PRE_ROLL: u32 = 0x56BB;
    pub const CONTENT_ENCODINGS: u32 = 0x6D80;
    pub const VIDEO: u32 = 0xE0;
    pub const PIXEL_WIDTH: u32 = 0xB0;
    pub const PIXEL_HEIGHT: u32 = 0xBA;
    pub const DISPLAY_WIDTH: u32 = 0x54B0;
    pub const DISPLAY_HEIGHT: u32 = 0x54BA;
    pub const AUDIO: u32 = 0xE1;
    pub const SAMPLING_FREQUENCY: u32 = 0xB5;
    pub const OUTPUT_SAMPLING_FREQUENCY: u32 = 0x78B5;
    pub const CHANNELS: u32 = 0x9F;
    pub const BIT_DEPTH: u32 = 0x6264;
    // Cluster.
    pub const TIMESTAMP: u32 = 0xE7;
    pub const SILENT_TRACKS: u32 = 0x5854;
    pub const POSITION: u32 = 0xA7;
    pub const PREV_SIZE: u32 = 0xAB;
    pub const SIMPLE_BLOCK: u32 = 0xA3;
    pub const BLOCK_GROUP: u32 = 0xA0;
    pub const ENCRYPTED_BLOCK: u32 = 0xAF;
    // BlockGroup.
    pub const BLOCK: u32 = 0xA1;
    pub const BLOCK_DURATION: u32 = 0x9B;
    pub const REFERENCE_BLOCK: u32 = 0xFB;
    pub const DISCARD_PADDING: u32 = 0x75A2;
    // Cues.
    pub const CUE_POINT: u32 = 0xBB;
    pub const CUE_TIME: u32 = 0xB3;
    pub const CUE_TRACK_POSITIONS: u32 = 0xB7;
    pub const CUE_TRACK: u32 = 0xF7;
    pub const CUE_CLUSTER_POSITION: u32 = 0xF1;
    pub const CUE_RELATIVE_POSITION: u32 = 0xF0;
    pub const CUE_DURATION: u32 = 0xB2;
    pub const CUE_BLOCK_NUMBER: u32 = 0x5378;
}

/// Largest element we are willing to hold in memory in one piece (Info,
/// Tracks, Cues or a single block). A real 4K keyframe is a few MB; anything
/// near this limit is corrupt or hostile.
const MAX_BUFFERED_ELEMENT: u64 = 256 * 1024 * 1024;

/// Default TimestampScale: one tick is one millisecond (RFC 9559
/// Section 5.1.2.1).
const DEFAULT_TIMESTAMP_SCALE: u64 = 1_000_000;

/// Something in the stream that we could not make sense of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebmError {
    /// The input ended in the middle of an element.
    UnexpectedEof,
    /// A variable-size integer starting with a zero byte (longer than eight
    /// bytes), which Matroska never uses.
    InvalidVint,
    /// An Element ID longer than four bytes, or with all-zero or all-one
    /// data bits (RFC 8794 Section 5).
    InvalidElementId,
    /// An element other than Segment or Cluster used the "unknown size"
    /// value. Only those two may (RFC 9559 Section 6.2 / `unknownsizeallowed`).
    UnknownSizeNotAllowed(u32),
    /// An element we must buffer declares a size above our safety limit.
    ElementTooLarge { id: u32, size: u64 },
    /// A child element runs past the end of its parent.
    ElementOverflowsParent(u32),
    /// An element's payload is malformed.
    BadElement { id: u32, reason: &'static str },
    /// The EBML header's DocType is neither `webm` nor `matroska`.
    UnsupportedDocType(String),
    /// The EBML header requires a reader version we do not implement.
    UnsupportedVersion,
    /// A Block or SimpleBlock is malformed.
    BadBlock(&'static str),
    /// A block's lacing header is inconsistent with its size.
    BadLacing(&'static str),
}

impl fmt::Display for WebmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WebmError::UnexpectedEof => write!(f, "unexpected end of WebM data"),
            WebmError::InvalidVint => write!(f, "invalid EBML variable-size integer"),
            WebmError::InvalidElementId => write!(f, "invalid EBML element ID"),
            WebmError::UnknownSizeNotAllowed(id) => {
                write!(f, "element 0x{id:X} may not have an unknown size")
            }
            WebmError::ElementTooLarge { id, size } => {
                write!(f, "element 0x{id:X} is too large ({size} bytes)")
            }
            WebmError::ElementOverflowsParent(id) => {
                write!(f, "element 0x{id:X} extends past its parent")
            }
            WebmError::BadElement { id, reason } => {
                write!(f, "malformed element 0x{id:X}: {reason}")
            }
            WebmError::UnsupportedDocType(t) => write!(f, "unsupported EBML DocType {t:?}"),
            WebmError::UnsupportedVersion => write!(f, "unsupported EBML read version"),
            WebmError::BadBlock(r) => write!(f, "malformed block: {r}"),
            WebmError::BadLacing(r) => write!(f, "malformed block lacing: {r}"),
        }
    }
}

impl std::error::Error for WebmError {}

/// Segment-wide information from the Info element (RFC 9559 Section 5.1.2).
#[derive(Debug, Clone, PartialEq)]
pub struct SegmentInfo {
    /// Nanoseconds per timestamp tick. Defaults to 1 000 000 (milliseconds).
    pub timestamp_scale: u64,
    /// Duration in nanoseconds, if the muxer wrote one (live streams don't).
    pub duration_ns: Option<f64>,
    pub title: Option<String>,
    pub muxing_app: Option<String>,
    pub writing_app: Option<String>,
}

impl Default for SegmentInfo {
    fn default() -> Self {
        SegmentInfo {
            timestamp_scale: DEFAULT_TIMESTAMP_SCALE,
            duration_ns: None,
            title: None,
            muxing_app: None,
            writing_app: None,
        }
    }
}

/// TrackType values (RFC 9559 Section 5.1.4.1.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Video,
    Audio,
    Complex,
    Logo,
    Subtitle,
    Buttons,
    Control,
    Metadata,
    /// A value not defined by the specification.
    Other(u64),
}

impl TrackKind {
    fn from_code(code: u64) -> TrackKind {
        match code {
            1 => TrackKind::Video,
            2 => TrackKind::Audio,
            3 => TrackKind::Complex,
            0x10 => TrackKind::Logo,
            0x11 => TrackKind::Subtitle,
            0x12 => TrackKind::Buttons,
            0x20 => TrackKind::Control,
            0x21 => TrackKind::Metadata,
            other => TrackKind::Other(other),
        }
    }
}

/// Video settings of a track (RFC 9559 Section 5.1.4.1.28).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoSettings {
    pub pixel_width: u64,
    pub pixel_height: u64,
    /// Display size, in DisplayUnit (pixels by default); when absent the
    /// display size equals the pixel size.
    pub display_width: Option<u64>,
    pub display_height: Option<u64>,
}

/// Audio settings of a track (RFC 9559 Section 5.1.4.1.29).
#[derive(Debug, Clone, PartialEq)]
pub struct AudioSettings {
    /// Sampling frequency in Hz (default 8000).
    pub sampling_frequency: f64,
    /// Output sampling frequency when it differs (e.g. HE-AAC SBR).
    pub output_sampling_frequency: Option<f64>,
    /// Channel count (default 1).
    pub channels: u64,
    pub bit_depth: Option<u64>,
}

/// One TrackEntry (RFC 9559 Section 5.1.4.1).
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    /// The number blocks refer to. Never 0.
    pub number: u64,
    pub uid: Option<u64>,
    pub kind: TrackKind,
    /// Codec ID such as `V_VP9`, `V_VP8`, `A_OPUS`, `A_VORBIS`.
    pub codec_id: String,
    /// Codec initialisation data (e.g. the OpusHead packet, the three Vorbis
    /// headers in Xiph lacing, or a vpcC-like record). Empty when absent.
    pub codec_private: Vec<u8>,
    /// Nanoseconds per frame, if constant.
    pub default_duration_ns: Option<u64>,
    /// Decoder delay in nanoseconds (Opus pre-skip).
    pub codec_delay_ns: u64,
    /// How much audio to decode and discard after a seek, in nanoseconds.
    pub seek_pre_roll_ns: u64,
    pub enabled: bool,
    pub default: bool,
    pub name: Option<String>,
    /// Language (default `"eng"` per the specification).
    pub language: Option<String>,
    pub video: Option<VideoSettings>,
    pub audio: Option<AudioSettings>,
    /// True when the track has ContentEncodings (compression or
    /// encryption). Frames of such a track are returned as stored, which a
    /// decoder cannot use directly.
    pub content_encoded: bool,
}

/// Where one track's data for a cue point lives
/// (CueTrackPositions, RFC 9559 Section 5.1.5.1.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CueTrackPosition {
    pub track: u64,
    /// Offset of the Cluster, relative to the start of the Segment's data
    /// (see [`Demuxer::segment_data_offset`]).
    pub cluster_position: u64,
    /// Offset of the block relative to the Cluster's data, if given.
    pub relative_position: Option<u64>,
    /// Duration of the referenced block in nanoseconds, if given.
    pub duration_ns: Option<u64>,
    /// 1-based number of the block in the Cluster, if given.
    pub block_number: Option<u64>,
}

/// One entry of the Cues seek index (RFC 9559 Section 5.1.5.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CuePoint {
    pub time_ns: u64,
    pub positions: Vec<CueTrackPosition>,
}

/// One coded frame, ready for a decoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// The TrackNumber this frame belongs to (see [`Track::number`]).
    pub track: u64,
    /// Presentation timestamp in nanoseconds. It can be negative: a block's
    /// timestamp is relative to its Cluster and may point before it.
    pub timestamp_ns: i64,
    /// Duration in nanoseconds, from BlockDuration or the track's
    /// DefaultDuration, when known.
    pub duration_ns: Option<u64>,
    /// True for a frame that can be decoded without earlier frames: the
    /// SimpleBlock keyframe flag, or a BlockGroup without ReferenceBlock.
    pub keyframe: bool,
    /// The frame is to be decoded but not shown.
    pub invisible: bool,
    /// The frame may be dropped without breaking later frames.
    pub discardable: bool,
    /// Nanoseconds of decoded audio to drop at the end of this frame
    /// (DiscardPadding, used by Opus for the last packet). Negative values
    /// drop from the start.
    pub discard_padding_ns: Option<i64>,
    pub data: Vec<u8>,
}

/// A master element we have entered (Segment or Cluster) rather than
/// buffered, with its absolute end offset if the size is known.
#[derive(Debug, Clone, Copy)]
struct Open {
    id: u32,
    end: Option<u64>,
}

/// Incremental WebM/Matroska demuxer. See the module documentation.
#[derive(Debug, Default)]
pub struct Demuxer {
    /// Bytes received but not yet consumed start at `buf[buf_pos]`.
    buf: Vec<u8>,
    buf_pos: usize,
    /// Absolute stream offset of `buf[0]`.
    base: u64,
    /// Bytes of an ignored element still to be dropped as they arrive.
    skip: u64,
    /// The Segment/Cluster elements we are currently inside.
    stack: Vec<Open>,
    doc_type: Option<String>,
    info: SegmentInfo,
    tracks: Vec<Track>,
    tracks_seen: bool,
    cues: Vec<CuePoint>,
    segment_data_offset: Option<u64>,
    /// Timestamp of the current Cluster, in ticks.
    cluster_timestamp: Option<u64>,
    frames: VecDeque<Frame>,
    /// Once an error happens, the stream framing is lost; every later call
    /// reports the same error.
    error: Option<WebmError>,
}

impl Demuxer {
    pub fn new() -> Demuxer {
        Demuxer::default()
    }

    /// Feeds the next chunk of the byte stream and demuxes as far as the
    /// data allows. Frames found are queued for [`Demuxer::next_frame`].
    ///
    /// A chunk may end anywhere, even inside an element header. After an
    /// error the demuxer is stuck: the error is returned again on every call.
    pub fn push(&mut self, chunk: &[u8]) -> Result<(), WebmError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        self.buf.extend_from_slice(chunk);
        let result = self.run();
        // Drop consumed bytes so the buffer only ever holds the element
        // currently being received.
        if self.buf_pos > 0 {
            self.buf.drain(..self.buf_pos);
            self.base += self.buf_pos as u64;
            self.buf_pos = 0;
        }
        if let Err(e) = &result {
            self.error = Some(e.clone());
        }
        result
    }

    /// Signals the end of the stream. Unknown-size elements end here
    /// (RFC 8794 Section 6.2); a partially received element or a known-size
    /// Segment/Cluster that has not reached its end is an
    /// [`WebmError::UnexpectedEof`]. Frames queued before remain available.
    pub fn finish(&mut self) -> Result<(), WebmError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        let pos = self.position();
        let truncated = self.skip > 0
            || self.buf_pos < self.buf.len()
            || self
                .stack
                .iter()
                .any(|o| o.end.is_some_and(|end| end > pos));
        self.stack.clear();
        if truncated {
            self.error = Some(WebmError::UnexpectedEof);
            return Err(WebmError::UnexpectedEof);
        }
        Ok(())
    }

    /// Drops a partially received element and any error, keeping the EBML
    /// header, Info, Tracks and Cues. This is the "reset parser state" step
    /// of Media Source Extensions (W3C MSE "reset parser state", after `abort()`
    /// or an append error): the next byte pushed must start an element,
    /// normally a Cluster or a new initialization segment. If a Segment was
    /// open it stays open, with an unknown size from now on (see
    /// [`Demuxer::forget_segment_size`]); an open Cluster is closed.
    pub fn reset_parser(&mut self) {
        self.buf.clear();
        self.buf_pos = 0;
        self.skip = 0;
        self.cluster_timestamp = None;
        self.error = None;
        let in_segment = self.stack.iter().any(|o| o.id == id::SEGMENT);
        self.stack.clear();
        if in_segment {
            self.stack.push(Open { id: id::SEGMENT, end: None });
        }
    }

    /// Treats the open Segment as one of unknown size (RFC 8794 Section
    /// 6.2). With Media Source Extensions the bytes appended are not the
    /// file's bytes in order: a player appends the initialization segment,
    /// then whichever Clusters it fetched (by byte range, after a seek, or
    /// again), so a known Segment size says nothing about where the
    /// appended stream ends.
    pub fn forget_segment_size(&mut self) {
        for open in &mut self.stack {
            if open.id == id::SEGMENT {
                open.end = None;
            }
        }
    }

    /// Takes the oldest demuxed frame, if any.
    pub fn next_frame(&mut self) -> Option<Frame> {
        self.frames.pop_front()
    }

    /// Takes every demuxed frame queued so far.
    pub fn take_frames(&mut self) -> Vec<Frame> {
        self.frames.drain(..).collect()
    }

    /// The EBML DocType (`"webm"` or `"matroska"`), once the header is in.
    pub fn doc_type(&self) -> Option<&str> {
        self.doc_type.as_deref()
    }

    /// Segment information. Holds defaults until the Info element arrives.
    pub fn info(&self) -> &SegmentInfo {
        &self.info
    }

    /// The tracks of the latest Tracks element (empty until it arrives).
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// Looks a track up by its TrackNumber.
    pub fn track(&self, number: u64) -> Option<&Track> {
        self.tracks.iter().find(|t| t.number == number)
    }

    /// True once the EBML header and Tracks have been parsed: what MSE calls
    /// having received the initialisation segment.
    pub fn is_initialized(&self) -> bool {
        self.doc_type.is_some() && self.tracks_seen
    }

    /// Cue points seen so far, in stream order.
    pub fn cues(&self) -> &[CuePoint] {
        &self.cues
    }

    /// Absolute stream offset of the first byte of the current Segment's
    /// data. Cue positions and SeekHead positions are relative to it.
    pub fn segment_data_offset(&self) -> Option<u64> {
        self.segment_data_offset
    }

    /// Absolute offset of the next byte to be parsed.
    fn position(&self) -> u64 {
        self.base + self.buf_pos as u64
    }

    /// The parsing loop: reads element headers, enters Segment and Cluster,
    /// handles complete elements we care about and skips the rest. Returns
    /// `Ok(())` when it needs more data.
    fn run(&mut self) -> Result<(), WebmError> {
        loop {
            if self.skip > 0 {
                let available = (self.buf.len() - self.buf_pos) as u64;
                let n = available.min(self.skip);
                // n <= available, which is a usize.
                self.buf_pos += n as usize;
                self.skip -= n;
                if self.skip > 0 {
                    return Ok(());
                }
            }
            let pos = self.position();

            // Close every entered element whose known end we have reached;
            // that also closes unknown-size children inside it.
            if let Some(i) = self
                .stack
                .iter()
                .position(|o| o.end.is_some_and(|end| pos >= end))
            {
                self.stack.truncate(i);
                continue;
            }

            let avail = &self.buf[self.buf_pos..];
            if avail.is_empty() {
                return Ok(());
            }
            let Some((elem_id, id_len)) = read_id(avail)? else {
                return Ok(());
            };
            let Some((size, size_len)) = read_size(&avail[id_len..])? else {
                return Ok(());
            };
            let header_len = id_len + size_len;
            let data_start = pos + header_len as u64;

            // An unknown-size element ends where an element appears that
            // cannot be its child (RFC 8794 Section 6.2).
            while let Some(top) = self.stack.last() {
                if top.end.is_none() && !is_child_of(top.id, elem_id) {
                    self.stack.pop();
                } else {
                    break;
                }
            }

            // A known-size element must fit inside the innermost parent
            // whose end we know.
            if let (Some(size), Some(parent_end)) =
                (size, self.stack.iter().rev().find_map(|o| o.end))
                && data_start
                    .checked_add(size)
                    .is_none_or(|end| end > parent_end)
            {
                return Err(WebmError::ElementOverflowsParent(elem_id));
            }

            let parent = self.stack.last().map(|o| o.id);
            match classify(parent, elem_id) {
                Action::Enter => {
                    if elem_id == id::SEGMENT {
                        self.segment_data_offset = Some(data_start);
                    }
                    // A new Cluster (or Segment) must set its own Timestamp
                    // before any block.
                    self.cluster_timestamp = None;
                    self.stack.push(Open {
                        id: elem_id,
                        end: size.map(|s| data_start + s),
                    });
                    self.buf_pos += header_len;
                }
                Action::Skip => {
                    let size = size.ok_or(WebmError::UnknownSizeNotAllowed(elem_id))?;
                    self.buf_pos += header_len;
                    self.skip = size;
                }
                Action::Parse => {
                    let size = size.ok_or(WebmError::UnknownSizeNotAllowed(elem_id))?;
                    if size > MAX_BUFFERED_ELEMENT {
                        return Err(WebmError::ElementTooLarge { id: elem_id, size });
                    }
                    let total = header_len + size as usize;
                    if avail.len() < total {
                        return Ok(());
                    }
                    let start = self.buf_pos + header_len;
                    let end = self.buf_pos + total;
                    // Lend the buffer out so the handler can borrow the
                    // payload while updating the rest of `self`.
                    let buf = std::mem::take(&mut self.buf);
                    let result = self.handle(elem_id, &buf[start..end]);
                    self.buf = buf;
                    result?;
                    self.buf_pos = end;
                }
            }
        }
    }

    /// Handles one fully buffered element that [`classify`] picked.
    fn handle(&mut self, elem_id: u32, payload: &[u8]) -> Result<(), WebmError> {
        match elem_id {
            id::EBML => {
                self.doc_type = Some(parse_ebml_header(payload)?);
            }
            id::INFO => self.info = parse_info(payload)?,
            id::TRACKS => {
                self.tracks = parse_tracks(payload)?;
                self.tracks_seen = true;
            }
            id::CUES => {
                let scale = self.info.timestamp_scale;
                self.cues.extend(parse_cues(payload, scale)?);
            }
            id::TIMESTAMP => self.cluster_timestamp = Some(uint(elem_id, payload)?),
            id::SIMPLE_BLOCK => self.emit_block(payload, None, None, None)?,
            id::BLOCK_GROUP => self.handle_block_group(payload)?,
            _ => {}
        }
        Ok(())
    }

    /// A BlockGroup (RFC 9559 Section 5.1.3.5): a Block plus optional
    /// BlockDuration, ReferenceBlock(s) and DiscardPadding.
    fn handle_block_group(&mut self, payload: &[u8]) -> Result<(), WebmError> {
        let mut block = None;
        let mut duration = None;
        let mut has_reference = false;
        let mut discard_padding = None;
        for child in Children::new(payload) {
            let (cid, data) = child?;
            match cid {
                id::BLOCK => block = Some(data),
                id::BLOCK_DURATION => duration = Some(uint(cid, data)?),
                id::REFERENCE_BLOCK => has_reference = true,
                id::DISCARD_PADDING => discard_padding = Some(sint(cid, data)?),
                _ => {}
            }
        }
        let block = block.ok_or(WebmError::BadElement {
            id: id::BLOCK_GROUP,
            reason: "BlockGroup without Block",
        })?;
        self.emit_block(block, Some(!has_reference), duration, discard_padding)
    }

    /// Parses a Block/SimpleBlock payload and queues its frames.
    ///
    /// `keyframe` is `None` for a SimpleBlock (the flag byte says) and
    /// `Some` for a Block (decided by the BlockGroup). Laced frames get
    /// consecutive timestamps when the track has a DefaultDuration; without
    /// one they all share the block timestamp, which is all the format says.
    fn emit_block(
        &mut self,
        payload: &[u8],
        keyframe: Option<bool>,
        block_duration: Option<u64>,
        discard_padding: Option<i64>,
    ) -> Result<(), WebmError> {
        let raw = parse_block(payload)?;
        let cluster_ts = self
            .cluster_timestamp
            .ok_or(WebmError::BadBlock("block before the Cluster Timestamp"))?;
        let scale = self.info.timestamp_scale;
        let default_duration = self.track(raw.track).and_then(|t| t.default_duration_ns);
        let base_ns = (i128::from(cluster_ts) + i128::from(raw.timestamp)) * i128::from(scale);
        // The keyframe and discardable bits only exist in SimpleBlock; in a
        // Block they are reserved (RFC 9559 Section 10.1).
        let discardable = keyframe.is_none() && raw.flags & FLAG_DISCARDABLE != 0;
        let keyframe = keyframe.unwrap_or(raw.flags & FLAG_KEYFRAME != 0);
        let count = raw.frames.len();
        let duration_ns = match block_duration {
            Some(d) if count == 1 => d.checked_mul(scale),
            _ => default_duration,
        };
        for (i, data) in raw.frames.into_iter().enumerate() {
            let offset = i128::from(default_duration.unwrap_or(0)) * i as i128;
            let timestamp_ns = i64::try_from(base_ns + offset)
                .map_err(|_| WebmError::BadBlock("timestamp out of range"))?;
            self.frames.push_back(Frame {
                track: raw.track,
                timestamp_ns,
                duration_ns,
                keyframe,
                invisible: raw.flags & FLAG_INVISIBLE != 0,
                discardable,
                // DiscardPadding applies to the end of the whole block.
                discard_padding_ns: if i + 1 == count {
                    discard_padding
                } else {
                    None
                },
                data: data.to_vec(),
            });
        }
        Ok(())
    }
}

/// What to do with an element, given the element we are inside.
enum Action {
    /// Master element we descend into without buffering it.
    Enter,
    /// Element we buffer whole and hand to [`Demuxer::handle`].
    Parse,
    /// Element we drop as it streams past.
    Skip,
}

fn classify(parent: Option<u32>, elem: u32) -> Action {
    match (parent, elem) {
        (None, id::EBML) => Action::Parse,
        (None, id::SEGMENT) => Action::Enter,
        (Some(id::SEGMENT), id::CLUSTER) => Action::Enter,
        (Some(id::SEGMENT), id::INFO | id::TRACKS | id::CUES) => Action::Parse,
        (Some(id::CLUSTER), id::TIMESTAMP | id::SIMPLE_BLOCK | id::BLOCK_GROUP) => Action::Parse,
        _ => Action::Skip,
    }
}

/// Whether `child` may appear directly inside an unknown-size `parent`.
/// Used to find where an unknown-size element ends (RFC 8794 Section 6.2).
fn is_child_of(parent: u32, child: u32) -> bool {
    if matches!(child, id::VOID | id::CRC32) {
        return true;
    }
    match parent {
        id::SEGMENT => matches!(
            child,
            id::SEEK_HEAD
                | id::INFO
                | id::TRACKS
                | id::CLUSTER
                | id::CUES
                | id::ATTACHMENTS
                | id::CHAPTERS
                | id::TAGS
        ),
        id::CLUSTER => matches!(
            child,
            id::TIMESTAMP
                | id::SILENT_TRACKS
                | id::POSITION
                | id::PREV_SIZE
                | id::SIMPLE_BLOCK
                | id::BLOCK_GROUP
                | id::ENCRYPTED_BLOCK
        ),
        _ => false,
    }
}

/// Parses the EBML header (RFC 8794 Section 11.2) and returns the DocType.
/// We read EBML version 1 only, and accept the `webm` and `matroska`
/// DocTypes (RFC 9559 Section 4.1; WebM is a Matroska subset).
fn parse_ebml_header(payload: &[u8]) -> Result<String, WebmError> {
    let mut doc_type = String::from("matroska");
    for child in Children::new(payload) {
        let (cid, data) = child?;
        match cid {
            id::EBML_READ_VERSION => {
                if uint(cid, data)? != 1 {
                    return Err(WebmError::UnsupportedVersion);
                }
            }
            id::DOC_TYPE => doc_type = string(data),
            id::DOC_TYPE_VERSION | id::DOC_TYPE_READ_VERSION => {
                // All Matroska versions so far (1 to 4) are readable by a
                // version 4 reader; newer ones only add elements we skip.
            }
            _ => {}
        }
    }
    if doc_type != "webm" && doc_type != "matroska" {
        return Err(WebmError::UnsupportedDocType(doc_type));
    }
    Ok(doc_type)
}

/// Parses Info (RFC 9559 Section 5.1.2). Duration is stored in ticks, so
/// it is scaled by TimestampScale, which may come after it.
fn parse_info(payload: &[u8]) -> Result<SegmentInfo, WebmError> {
    let mut info = SegmentInfo::default();
    let mut duration_ticks = None;
    for child in Children::new(payload) {
        let (cid, data) = child?;
        match cid {
            id::TIMESTAMP_SCALE => info.timestamp_scale = uint(cid, data)?,
            id::DURATION => duration_ticks = Some(float(cid, data)?),
            id::TITLE => info.title = Some(string(data)),
            id::MUXING_APP => info.muxing_app = Some(string(data)),
            id::WRITING_APP => info.writing_app = Some(string(data)),
            _ => {}
        }
    }
    if info.timestamp_scale == 0 {
        return Err(WebmError::BadElement {
            id: id::TIMESTAMP_SCALE,
            reason: "TimestampScale is 0",
        });
    }
    info.duration_ns = duration_ticks
        .filter(|d| d.is_finite() && *d >= 0.0)
        .map(|d| d * info.timestamp_scale as f64);
    Ok(info)
}

/// Parses Tracks (RFC 9559 Section 5.1.4).
fn parse_tracks(payload: &[u8]) -> Result<Vec<Track>, WebmError> {
    let mut tracks = Vec::new();
    for child in Children::new(payload) {
        let (cid, data) = child?;
        if cid == id::TRACK_ENTRY {
            tracks.push(parse_track_entry(data)?);
        }
    }
    Ok(tracks)
}

fn parse_track_entry(payload: &[u8]) -> Result<Track, WebmError> {
    let mut track = Track {
        number: 0,
        uid: None,
        kind: TrackKind::Other(0),
        codec_id: String::new(),
        codec_private: Vec::new(),
        default_duration_ns: None,
        codec_delay_ns: 0,
        seek_pre_roll_ns: 0,
        enabled: true,
        default: true,
        name: None,
        language: None,
        video: None,
        audio: None,
        content_encoded: false,
    };
    for child in Children::new(payload) {
        let (cid, data) = child?;
        match cid {
            id::TRACK_NUMBER => track.number = uint(cid, data)?,
            id::TRACK_UID => track.uid = Some(uint(cid, data)?),
            id::TRACK_TYPE => track.kind = TrackKind::from_code(uint(cid, data)?),
            id::FLAG_ENABLED => track.enabled = uint(cid, data)? != 0,
            id::FLAG_DEFAULT => track.default = uint(cid, data)? != 0,
            id::DEFAULT_DURATION => {
                track.default_duration_ns = Some(uint(cid, data)?).filter(|&d| d > 0)
            }
            id::NAME => track.name = Some(string(data)),
            id::LANGUAGE => track.language = Some(string(data)),
            id::CODEC_ID => track.codec_id = string(data),
            id::CODEC_PRIVATE => track.codec_private = data.to_vec(),
            id::CODEC_DELAY => track.codec_delay_ns = uint(cid, data)?,
            id::SEEK_PRE_ROLL => track.seek_pre_roll_ns = uint(cid, data)?,
            id::CONTENT_ENCODINGS => track.content_encoded = true,
            id::VIDEO => track.video = Some(parse_video(data)?),
            id::AUDIO => track.audio = Some(parse_audio(data)?),
            _ => {}
        }
    }
    if track.number == 0 {
        return Err(WebmError::BadElement {
            id: id::TRACK_ENTRY,
            reason: "missing or zero TrackNumber",
        });
    }
    Ok(track)
}

fn parse_video(payload: &[u8]) -> Result<VideoSettings, WebmError> {
    let mut video = VideoSettings {
        pixel_width: 0,
        pixel_height: 0,
        display_width: None,
        display_height: None,
    };
    for child in Children::new(payload) {
        let (cid, data) = child?;
        match cid {
            id::PIXEL_WIDTH => video.pixel_width = uint(cid, data)?,
            id::PIXEL_HEIGHT => video.pixel_height = uint(cid, data)?,
            id::DISPLAY_WIDTH => video.display_width = Some(uint(cid, data)?),
            id::DISPLAY_HEIGHT => video.display_height = Some(uint(cid, data)?),
            _ => {}
        }
    }
    Ok(video)
}

fn parse_audio(payload: &[u8]) -> Result<AudioSettings, WebmError> {
    let mut audio = AudioSettings {
        sampling_frequency: 8000.0,
        output_sampling_frequency: None,
        channels: 1,
        bit_depth: None,
    };
    for child in Children::new(payload) {
        let (cid, data) = child?;
        match cid {
            id::SAMPLING_FREQUENCY => audio.sampling_frequency = float(cid, data)?,
            id::OUTPUT_SAMPLING_FREQUENCY => {
                audio.output_sampling_frequency = Some(float(cid, data)?)
            }
            id::CHANNELS => audio.channels = uint(cid, data)?,
            id::BIT_DEPTH => audio.bit_depth = Some(uint(cid, data)?),
            _ => {}
        }
    }
    Ok(audio)
}

/// Parses Cues (RFC 9559 Section 5.1.5). CueTime and CueDuration are in
/// ticks and are converted with the TimestampScale known at this point
/// (Info always precedes Cues in files written by real muxers).
fn parse_cues(payload: &[u8], scale: u64) -> Result<Vec<CuePoint>, WebmError> {
    let mut cues = Vec::new();
    for child in Children::new(payload) {
        let (cid, data) = child?;
        if cid != id::CUE_POINT {
            continue;
        }
        let mut time = None;
        let mut positions = Vec::new();
        for item in Children::new(data) {
            let (iid, idata) = item?;
            match iid {
                id::CUE_TIME => time = Some(uint(iid, idata)?),
                id::CUE_TRACK_POSITIONS => positions.push(parse_cue_position(idata, scale)?),
                _ => {}
            }
        }
        let time = time.ok_or(WebmError::BadElement {
            id: id::CUE_POINT,
            reason: "CuePoint without CueTime",
        })?;
        cues.push(CuePoint {
            time_ns: time.saturating_mul(scale),
            positions,
        });
    }
    Ok(cues)
}

fn parse_cue_position(payload: &[u8], scale: u64) -> Result<CueTrackPosition, WebmError> {
    let mut track = None;
    let mut cluster_position = None;
    let mut pos = CueTrackPosition {
        track: 0,
        cluster_position: 0,
        relative_position: None,
        duration_ns: None,
        block_number: None,
    };
    for child in Children::new(payload) {
        let (cid, data) = child?;
        match cid {
            id::CUE_TRACK => track = Some(uint(cid, data)?),
            id::CUE_CLUSTER_POSITION => cluster_position = Some(uint(cid, data)?),
            id::CUE_RELATIVE_POSITION => pos.relative_position = Some(uint(cid, data)?),
            id::CUE_DURATION => pos.duration_ns = Some(uint(cid, data)?.saturating_mul(scale)),
            id::CUE_BLOCK_NUMBER => pos.block_number = Some(uint(cid, data)?),
            _ => {}
        }
    }
    let bad = |reason| WebmError::BadElement {
        id: id::CUE_TRACK_POSITIONS,
        reason,
    };
    pos.track = track.ok_or(bad("missing CueTrack"))?;
    pos.cluster_position = cluster_position.ok_or(bad("missing CueClusterPosition"))?;
    Ok(pos)
}

/// Everything demuxed from a complete file.
#[derive(Debug, Clone, PartialEq)]
pub struct WebmFile {
    /// `"webm"` or `"matroska"`.
    pub doc_type: String,
    pub info: SegmentInfo,
    pub tracks: Vec<Track>,
    pub cues: Vec<CuePoint>,
    /// Absolute offset of the Segment's data; cue positions are relative
    /// to it.
    pub segment_data_offset: Option<u64>,
    /// All frames in file order (interleaved across tracks).
    pub frames: Vec<Frame>,
}

/// Demuxes a complete WebM or Matroska file held in memory.
///
/// Fails if the data is malformed, truncated, or does not start with an
/// EBML header.
pub fn parse(data: &[u8]) -> Result<WebmFile, WebmError> {
    let mut demuxer = Demuxer::new();
    demuxer.push(data)?;
    demuxer.finish()?;
    let doc_type = demuxer
        .doc_type
        .take()
        .ok_or(WebmError::UnsupportedDocType(String::from(
            "(no EBML header)",
        )))?;
    Ok(WebmFile {
        doc_type,
        frames: demuxer.take_frames(),
        info: demuxer.info,
        tracks: demuxer.tracks,
        cues: demuxer.cues,
        segment_data_offset: demuxer.segment_data_offset,
    })
}
