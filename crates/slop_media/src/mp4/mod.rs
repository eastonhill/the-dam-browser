//! ISO Base Media File Format (MP4) demuxer, plain and fragmented
//! (ISO/IEC 14496-12).
//!
//! The [`Demuxer`] is fed bytes in pieces of any size with [`Demuxer::push`],
//! which is how Media Source Extensions hands us data: first an *init
//! segment* (`ftyp` + `moov`), then *media segments* (`moof` + `mdat`), one
//! `appendBuffer` at a time. Plain (non-fragmented) files work through the
//! same interface: the `moov` sample tables (`stts`, `ctts`, `stsz`/`stz2`,
//! `stsc`, `stco`/`co64`, `stss`) are expanded into a sample list and the
//! samples are cut out of `mdat` as its bytes arrive, whether `moov` comes
//! before or after `mdat`.
//!
//! What comes out:
//! - [`Track`]s: id, kind, codec, timescale, size or sample rate/channels,
//!   and the codec configuration box (`avcC`, `vpcC`, `av1C`, `dOps`, `esds`,
//!   ...) as raw bytes for the decoder.
//! - [`Sample`]s in stream order: track, decode time, presentation time
//!   (decode time plus composition offset), duration, keyframe flag and the
//!   sample bytes. Times are in the track's timescale.
//!
//! Not handled (yet): edit lists (`elst`), so presentation times are not
//! shifted by an initial edit; encrypted entries (`encv`/`enca`, `senc`);
//! `sidx`/`mfra` indexes (skipped); sample groups and auxiliary information.
//!
//! ```
//! use slop_media::mp4::Demuxer;
//! let mut demuxer = Demuxer::new();
//! demuxer.push(&[]).unwrap(); // feed init segment, then media segments
//! while let Some(sample) = demuxer.next_sample() {
//!     let _ = (sample.track_id, sample.pts, &sample.data);
//! }
//! ```

mod fragment;
mod movie;
mod reader;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::fmt;

use reader::read_header;

/// Upper bound on samples in one track table, and on samples waiting for
/// their bytes across all tracks and fragments, so corrupt counts cannot
/// make us allocate without limit. Four million samples is about 24 hours
/// of 48 kHz AAC.
const MAX_SAMPLES: usize = 1 << 22;

/// Upper bound on tracks in one `moov`. Real files have a handful.
const MAX_TRACKS: usize = 256;

/// Largest box other than `mdat` (and boxes we skip) that we buffer whole.
const MAX_BUFFERED_BOX: u64 = 1 << 28;

/// Why the input could not be demuxed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A box or structure ended early. The string names it.
    Truncated(&'static str),
    /// The data breaks a rule of ISO/IEC 14496-12.
    Invalid(&'static str),
    /// Valid, but beyond what this demuxer supports.
    Unsupported(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Truncated(what) => write!(f, "mp4: truncated {what}"),
            Error::Invalid(what) => write!(f, "mp4: invalid data: {what}"),
            Error::Unsupported(what) => write!(f, "mp4: unsupported: {what}"),
        }
    }
}

impl std::error::Error for Error {}

/// The `ftyp` box (§4.3): brands the file claims to follow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileType {
    pub major_brand: [u8; 4],
    pub minor_version: u32,
    pub compatible_brands: Vec<[u8; 4]>,
}

/// Movie-wide values from `mvhd` (§8.2.2) and `mvex`/`mehd` (§8.8.1–2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Movie {
    /// Units per second of `duration`.
    pub timescale: u32,
    /// Duration in `timescale` units (0 or all ones when unknown).
    pub duration: u64,
    /// True when `moov` has an `mvex`, i.e. movie fragments may follow.
    pub fragmented: bool,
    /// `mehd` fragment_duration, if present (movie timescale).
    pub fragment_duration: Option<u64>,
}

/// What a track carries, from the `hdlr` handler type (§8.4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    /// `vide`
    Video,
    /// `soun`
    Audio,
    /// Anything else (text, metadata, hint...).
    Other,
}

/// The codec of a sample entry, from its four-character type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// `avc1`/`avc3` (H.264), config `avcC`.
    Avc,
    /// `hvc1`/`hev1` (H.265), config `hvcC`.
    Hevc,
    /// `vp08`, config `vpcC`.
    Vp8,
    /// `vp09`, config `vpcC`.
    Vp9,
    /// `av01`, config `av1C`.
    Av1,
    /// `Opus`, config `dOps`.
    Opus,
    /// `mp4a` (usually AAC), config `esds`.
    Mp4a,
    /// `fLaC`, config `dfLa`.
    Flac,
    /// Anything else; see [`SampleEntry::fourcc`].
    Other,
}

/// Picture size from a `VisualSampleEntry` (§12.1.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoInfo {
    pub width: u16,
    pub height: u16,
}

/// Audio parameters from an `AudioSampleEntry` (§12.2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioInfo {
    pub channels: u16,
    /// Bits per sample as written in the entry (often 16 for compressed audio).
    pub sample_size: u16,
    /// Samples per second (integer part of the 16.16 field).
    pub sample_rate: u32,
}

/// A codec configuration box, kept as raw bytes. `data` is the box payload
/// after the 8-byte header; for full boxes (`vpcC`, `esds`, `dfLa`) it still
/// starts with the version and flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecConfig {
    pub fourcc: [u8; 4],
    pub data: Vec<u8>,
}

/// One entry of `stsd` (§8.5.2): how the samples of a track are coded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleEntry {
    /// The entry's box type, e.g. `b"vp09"`.
    pub fourcc: [u8; 4],
    pub codec: Codec,
    pub video: Option<VideoInfo>,
    pub audio: Option<AudioInfo>,
    pub config: Option<CodecConfig>,
}

/// Fragment defaults from `trex` (§8.8.3), used when neither `tfhd` nor
/// `trun` give a value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrackDefaults {
    pub description_index: u32,
    pub duration: u32,
    pub size: u32,
    pub flags: u32,
}

/// A track from `moov/trak`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    /// `tkhd` track_ID; [`Sample::track_id`] refers to it.
    pub id: u32,
    pub kind: TrackKind,
    /// The raw `hdlr` handler type.
    pub handler: [u8; 4],
    /// `mdhd` timescale: units per second of sample times.
    pub timescale: u32,
    /// `mdhd` duration in `timescale` units.
    pub duration: u64,
    /// ISO 639-2/T language code from `mdhd`, `und` when unset.
    pub language: [u8; 3],
    /// Presentation size from `tkhd` (integer part), 0 for audio.
    pub width: u32,
    pub height: u32,
    /// The sample entries of `stsd`; samples name one by 1-based index.
    pub entries: Vec<SampleEntry>,
    pub defaults: TrackDefaults,
}

impl Track {
    /// The first sample entry, which is the only one in nearly all files.
    pub fn entry(&self) -> Option<&SampleEntry> {
        self.entries.first()
    }

    /// The codec of the first sample entry.
    pub fn codec(&self) -> Codec {
        self.entry().map_or(Codec::Other, |e| e.codec)
    }

    /// The raw codec configuration of the first sample entry.
    pub fn config(&self) -> Option<&CodecConfig> {
        self.entry().and_then(|e| e.config.as_ref())
    }
}

/// One demuxed sample (an access unit: a video frame or a block of audio).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    pub track_id: u32,
    /// Decode time in the track's timescale.
    pub dts: u64,
    /// Presentation (composition) time: `dts` + composition offset.
    pub pts: i64,
    /// Duration in the track's timescale.
    pub duration: u32,
    /// A sync sample: decoding can start here.
    pub keyframe: bool,
    /// 1-based index into [`Track::entries`].
    pub description_index: u32,
    pub data: Vec<u8>,
}

/// Where one sample is in the file, and its times (see
/// [`Demuxer::pending_samples`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleRef {
    pub track_id: u32,
    /// Offset of the sample's first byte from the start of the file.
    pub offset: u64,
    pub size: u32,
    /// Decode time in the track's timescale.
    pub dts: u64,
    /// Presentation time: `dts` + composition offset.
    pub pts: i64,
    /// Duration in the track's timescale.
    pub duration: u32,
    pub keyframe: bool,
}

/// A sample whose position is known but whose bytes have not been cut out
/// yet. `offset` is an absolute offset in the pushed byte stream.
#[derive(Debug, Clone)]
struct PendingSample {
    track_id: u32,
    offset: u64,
    size: u32,
    dts: u64,
    pts: i64,
    duration: u32,
    keyframe: bool,
    description_index: u32,
}

impl PendingSample {
    fn end(&self) -> u64 {
        self.offset + self.size as u64
    }

    fn into_sample(self, data: Vec<u8>) -> Sample {
        Sample {
            track_id: self.track_id,
            dts: self.dts,
            pts: self.pts,
            duration: self.duration,
            keyframe: self.keyframe,
            description_index: self.description_index,
            data,
        }
    }
}

/// Where the top-level parser is.
#[derive(Debug, Clone, Copy)]
enum State {
    /// Expecting a box header.
    Header,
    /// Inside an `mdat` payload ending at `end` (absolute; `None` = end of
    /// stream).
    Mdat { end: Option<u64> },
    /// Inside a box we ignore.
    Skip { end: Option<u64> },
}

/// Streaming MP4 demuxer. See the [module documentation](self).
///
/// After an error the demuxer is in an unspecified (but safe) state; call
/// [`Demuxer::reset_parser`] (as MSE does on an append error) before pushing
/// more data.
#[derive(Debug)]
pub struct Demuxer {
    /// Bytes received but not yet consumed: `buf[head..]` starts at absolute
    /// stream offset `pos`.
    buf: Vec<u8>,
    head: usize,
    pos: u64,
    state: State,
    eos: bool,
    file_type: Option<FileType>,
    movie: Option<Movie>,
    tracks: Vec<Track>,
    /// Decode time after the last sample of each track (parallel to `tracks`).
    next_dts: Vec<u64>,
    last_sequence: Option<u32>,
    /// Samples waiting for their bytes, sorted by offset.
    pending: VecDeque<PendingSample>,
    /// `mdat` bytes that arrived before any `moov`: (absolute offset, bytes).
    retained: Vec<(u64, Vec<u8>)>,
    ready: VecDeque<Sample>,
}

impl Default for Demuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl Demuxer {
    pub fn new() -> Self {
        Demuxer {
            buf: Vec::new(),
            head: 0,
            pos: 0,
            state: State::Header,
            eos: false,
            file_type: None,
            movie: None,
            tracks: Vec::new(),
            next_dts: Vec::new(),
            last_sequence: None,
            pending: VecDeque::new(),
            retained: Vec::new(),
            ready: VecDeque::new(),
        }
    }

    /// Demuxes a complete file in one go.
    pub fn parse_all(data: &[u8]) -> Result<(Vec<Track>, Vec<Sample>), Error> {
        let mut d = Demuxer::new();
        d.push(data)?;
        d.end_of_stream()?;
        let samples = d.ready.drain(..).collect();
        Ok((d.tracks, samples))
    }

    /// Appends bytes and parses every box that is now complete. Samples
    /// become available through [`Demuxer::next_sample`] as soon as their
    /// bytes have arrived.
    pub fn push(&mut self, data: &[u8]) -> Result<(), Error> {
        if self.head > 0 && self.head * 2 >= self.buf.len() {
            self.buf.drain(..self.head);
            self.head = 0;
        }
        self.buf.extend_from_slice(data);
        self.run()
    }

    /// Signals that no more bytes will come. Finishes a trailing box whose
    /// size field was 0 ("to end of file") and reports a truncated stream.
    pub fn end_of_stream(&mut self) -> Result<(), Error> {
        self.eos = true;
        self.run()?;
        match self.state {
            State::Header if self.avail().is_empty() => {}
            State::Header => return Err(Error::Truncated("top-level box")),
            State::Mdat { .. } => return Err(Error::Truncated("mdat")),
            State::Skip { end: None } => {}
            State::Skip { .. } => return Err(Error::Truncated("box")),
        }
        if !self.pending.is_empty() {
            return Err(Error::Truncated("sample data missing at end of stream"));
        }
        Ok(())
    }

    /// Drops partially received data and samples still waiting for bytes,
    /// keeping the tracks and the decode-time continuity. This is the MSE
    /// "reset parser state" step (after `abort()` or an append error); the
    /// next byte pushed must start a box.
    pub fn reset_parser(&mut self) {
        self.buf.clear();
        self.head = 0;
        self.state = State::Header;
        self.eos = false;
        self.pending.clear();
        self.retained.clear();
    }

    /// The `ftyp` box, once seen.
    pub fn file_type(&self) -> Option<&FileType> {
        self.file_type.as_ref()
    }

    /// Movie header values, once `moov` has been parsed.
    pub fn movie(&self) -> Option<&Movie> {
        self.movie.as_ref()
    }

    /// True once an init segment (`moov`) has been parsed.
    pub fn has_init(&self) -> bool {
        self.movie.is_some()
    }

    /// The tracks of the last `moov` (empty before it arrives).
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// The track with the given `tkhd` id.
    pub fn track(&self, id: u32) -> Option<&Track> {
        self.tracks.iter().find(|t| t.id == id)
    }

    /// The `mfhd` sequence number of the last movie fragment.
    pub fn last_fragment_sequence(&self) -> Option<u32> {
        self.last_sequence
    }

    /// Where the samples still waiting for their bytes are in the file, in
    /// file order. After the `moov` of a plain (not fragmented) file this is
    /// its whole sample table: a player that fetches byte ranges itself
    /// (to start before the file is all there, and to seek) cuts the
    /// samples out with it instead of pushing the `mdat`.
    pub fn pending_samples(&self) -> Vec<SampleRef> {
        self.pending
            .iter()
            .map(|p| SampleRef { track_id: p.track_id, offset: p.offset, size: p.size, dts: p.dts, pts: p.pts, duration: p.duration, keyframe: p.keyframe })
            .collect()
    }

    /// The next demuxed sample, in stream order.
    pub fn next_sample(&mut self) -> Option<Sample> {
        self.ready.pop_front()
    }

    /// Takes every demuxed sample available now.
    pub fn take_samples(&mut self) -> Vec<Sample> {
        self.ready.drain(..).collect()
    }

    fn avail(&self) -> &[u8] {
        &self.buf[self.head..]
    }

    fn consume(&mut self, n: usize) {
        self.head += n;
        self.pos += n as u64;
    }

    /// The top-level state machine.
    fn run(&mut self) -> Result<(), Error> {
        loop {
            match self.state {
                State::Header => {
                    let Some(header) = read_header(self.avail())? else {
                        return Ok(());
                    };
                    let start = self.pos;
                    let end = header.size.map(|s| start.saturating_add(s));
                    match &header.kind {
                        b"mdat" => {
                            self.consume(header.header_len);
                            self.state = State::Mdat { end };
                        }
                        b"ftyp" | b"styp" | b"moov" | b"moof" => {
                            let size = match header.size {
                                Some(s) => s,
                                None if self.eos => self.avail().len() as u64,
                                None => return Ok(()),
                            };
                            if size > MAX_BUFFERED_BOX {
                                return Err(Error::Unsupported("metadata box too large"));
                            }
                            if (self.avail().len() as u64) < size {
                                return Ok(());
                            }
                            let size = size as usize;
                            let payload = self.buf[self.head + header.header_len..self.head + size].to_vec();
                            self.consume(size);
                            self.handle_box(header.kind, &payload, start)?;
                        }
                        // A box type is four printable characters: anything
                        // else here is not a box (zeros, or bytes of
                        // another format), and nothing after it can be found.
                        kind if !kind.iter().all(|c| (0x20..0x7f).contains(c) || *c == 0xa9) => {
                            return Err(Error::Invalid("not a box type at the top level"));
                        }
                        _ => {
                            self.consume(header.header_len);
                            self.state = State::Skip { end };
                        }
                    }
                }
                State::Skip { end } => {
                    let n = match end {
                        Some(e) => (e - self.pos).min(self.avail().len() as u64) as usize,
                        None => self.avail().len(),
                    };
                    self.consume(n);
                    if end == Some(self.pos) {
                        self.state = State::Header;
                    } else {
                        return Ok(());
                    }
                }
                State::Mdat { end } => {
                    let end = match end {
                        None if self.eos => {
                            let e = self.pos + self.avail().len() as u64;
                            self.state = State::Mdat { end: Some(e) };
                            Some(e)
                        }
                        e => e,
                    };
                    self.run_mdat(end)?;
                    if end == Some(self.pos) {
                        self.state = State::Header;
                    } else {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// Consumes what is available of an `mdat` payload ending at `end`,
    /// cutting out every pending sample whose bytes are all here and keeping
    /// bytes still needed by the next pending sample.
    fn run_mdat(&mut self, end: Option<u64>) -> Result<(), Error> {
        let avail_end = self.pos + self.avail().len() as u64;
        let limit = end.map_or(avail_end, |e| e.min(avail_end));
        if self.movie.is_none() {
            // No sample tables yet (moov after mdat): keep the bytes.
            let n = (limit - self.pos) as usize;
            let bytes = &self.buf[self.head..self.head + n];
            match self.retained.last_mut() {
                Some((off, data)) if *off + data.len() as u64 == self.pos => data.extend_from_slice(bytes),
                _ => self.retained.push((self.pos, bytes.to_vec())),
            }
            self.consume(n);
            return Ok(());
        }
        while let Some(front) = self.pending.front() {
            if front.offset < self.pos {
                return Err(Error::Invalid("sample data is not inside an mdat"));
            }
            if let Some(e) = end {
                if front.offset >= e && !(front.size == 0 && front.offset == e) {
                    break; // belongs to a later mdat
                }
                if front.end() > e {
                    return Err(Error::Invalid("sample data runs past the end of mdat"));
                }
            }
            if front.end() > limit {
                break; // wait for more bytes
            }
            let from = self.head + (front.offset - self.pos) as usize;
            let data = self.buf[from..from + front.size as usize].to_vec();
            if let Some(p) = self.pending.pop_front() {
                self.ready.push_back(p.into_sample(data));
            }
        }
        let keep_from = match self.pending.front() {
            Some(f) if f.offset < limit => f.offset,
            _ => limit,
        };
        self.consume((keep_from - self.pos) as usize);
        Ok(())
    }

    fn handle_box(&mut self, kind: [u8; 4], payload: &[u8], start: u64) -> Result<(), Error> {
        match &kind {
            b"ftyp" => self.file_type = Some(movie::parse_ftyp(payload)?),
            b"styp" => {} // segment type (§8.16.2): nothing we need
            b"moov" => self.handle_moov(payload)?,
            b"moof" => {
                if self.movie.is_none() {
                    return Err(Error::Invalid("moof before moov"));
                }
                let frag = fragment::parse_moof(payload, start, &self.tracks, &mut self.next_dts)?;
                // A run of moofs with no mdat between them would otherwise
                // queue samples without limit.
                if self.pending.len() + frag.samples.len() > MAX_SAMPLES {
                    return Err(Error::Unsupported("too many samples waiting for data"));
                }
                self.last_sequence = Some(frag.sequence);
                self.add_pending(frag.samples);
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_moov(&mut self, payload: &[u8]) -> Result<(), Error> {
        let parsed = movie::parse_moov(payload)?;
        // One budget for every track (and samples still queued), checked
        // before anything is built: per-track caps alone let a small moov
        // with many tracks ask for gigabytes.
        let total = parsed
            .tables
            .iter()
            .fold(self.pending.len() as u64, |n, t| n + t.sample_count() as u64);
        if total > MAX_SAMPLES as u64 {
            return Err(Error::Unsupported("too many samples in moov"));
        }
        let mut samples = Vec::new();
        let mut next_dts = Vec::with_capacity(parsed.tracks.len());
        for (track, table) in parsed.tracks.iter().zip(&parsed.tables) {
            let (s, end_dts) = movie::build_samples(track, table)?;
            samples.extend(s);
            // A later init segment (MSE re-initialisation) keeps the timeline
            // of tracks it shares with the previous one.
            let prev = self
                .tracks
                .iter()
                .position(|t| t.id == track.id)
                .map_or(0, |i| self.next_dts[i]);
            next_dts.push(end_dts.max(prev));
        }
        self.movie = Some(parsed.movie);
        self.tracks = parsed.tracks;
        self.next_dts = next_dts;
        self.add_pending(samples);

        // Cut samples out of mdat bytes that arrived before this moov.
        let retained = std::mem::take(&mut self.retained);
        for (off, data) in &retained {
            let chunk_end = off + data.len() as u64;
            while let Some(front) = self.pending.front() {
                if front.offset < *off {
                    return Err(Error::Invalid("sample data is not inside an mdat"));
                }
                if front.end() > chunk_end || (front.offset >= chunk_end && front.size > 0) {
                    break;
                }
                let from = (front.offset - off) as usize;
                let bytes = data[from..from + front.size as usize].to_vec();
                if let Some(p) = self.pending.pop_front() {
                    self.ready.push_back(p.into_sample(bytes));
                }
            }
        }
        Ok(())
    }

    /// Adds samples to the pending queue, keeping it sorted by offset (stable,
    /// so samples at equal offsets keep their decode order).
    fn add_pending(&mut self, samples: Vec<PendingSample>) {
        if samples.is_empty() {
            return;
        }
        let was_sorted_tail = match (self.pending.back(), samples.first()) {
            (Some(b), Some(f)) => b.offset <= f.offset,
            _ => true,
        };
        let new_sorted = samples.windows(2).all(|w| w[0].offset <= w[1].offset);
        self.pending.extend(samples);
        if !(was_sorted_tail && new_sorted) {
            self.pending.make_contiguous().sort_by_key(|s| s.offset);
        }
    }
}
