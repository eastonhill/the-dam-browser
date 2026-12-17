//! The initialisation part of a file: `ftyp` and `moov` with its tracks,
//! sample descriptions, sample tables and `mvex` defaults
//! (ISO/IEC 14496-12 §4.3, §8.2–§8.8.3).

use super::reader::{Reader, children};
use super::{
    AudioInfo, Codec, CodecConfig, Error, FileType, MAX_SAMPLES, MAX_TRACKS, Movie, PendingSample,
    SampleEntry, Track, TrackDefaults, TrackKind, VideoInfo,
};

/// Parses an `ftyp` (or `styp`) payload (§4.3).
pub(super) fn parse_ftyp(payload: &[u8]) -> Result<FileType, Error> {
    let mut r = Reader::new(payload, "ftyp");
    let major_brand = r.fourcc()?;
    let minor_version = r.u32()?;
    let mut compatible_brands = Vec::new();
    while r.remaining() >= 4 {
        compatible_brands.push(r.fourcc()?);
    }
    Ok(FileType { major_brand, minor_version, compatible_brands })
}

/// The raw sample tables of one track (§8.6–§8.7), kept until they are turned
/// into a sample list by [`build_samples`].
#[derive(Default)]
pub(super) struct SampleTables {
    /// `stts`: (sample_count, sample_delta).
    stts: Vec<(u32, u32)>,
    /// `ctts`: (sample_count, sample_offset).
    ctts: Vec<(u32, i64)>,
    /// `stsz`/`stz2`: either one size for all samples or a size per sample.
    constant_size: u32,
    sizes: Vec<u32>,
    sample_count: u32,
    /// `stsc`: (first_chunk, samples_per_chunk, sample_description_index).
    stsc: Vec<(u32, u32, u32)>,
    /// `stco`/`co64`: absolute file offset of each chunk.
    chunk_offsets: Vec<u64>,
    /// `stss`: 1-based numbers of sync samples; `None` means every sample is
    /// a sync sample (§8.6.2.1).
    stss: Option<Vec<u32>>,
}

impl SampleTables {
    /// Samples the tables declare (`stsz`/`stz2` sample_count).
    pub(super) fn sample_count(&self) -> u32 {
        self.sample_count
    }
}

/// Everything learned from a `moov` box.
pub(super) struct ParsedMoov {
    pub movie: Movie,
    pub tracks: Vec<Track>,
    /// Sample tables, in the same order as `tracks`.
    pub tables: Vec<SampleTables>,
}

/// Parses a `moov` payload (§8.2.1).
pub(super) fn parse_moov(payload: &[u8]) -> Result<ParsedMoov, Error> {
    let mut movie = Movie { timescale: 0, duration: 0, fragmented: false, fragment_duration: None };
    let mut tracks = Vec::new();
    let mut tables = Vec::new();
    let mut trex = Vec::new();
    for child in children(payload) {
        let (kind, body) = child?;
        match &kind {
            b"mvhd" => parse_mvhd(body, &mut movie)?,
            b"trak" => {
                if tracks.len() >= MAX_TRACKS {
                    return Err(Error::Unsupported("too many tracks"));
                }
                let (track, table) = parse_trak(body)?;
                tracks.push(track);
                tables.push(table);
            }
            b"mvex" => {
                movie.fragmented = true;
                parse_mvex(body, &mut movie, &mut trex)?;
            }
            _ => {}
        }
    }
    for (track_id, defaults) in trex {
        if let Some(t) = tracks.iter_mut().find(|t| t.id == track_id) {
            t.defaults = defaults;
        }
    }
    Ok(ParsedMoov { movie, tracks, tables })
}

/// `mvhd` (§8.2.2): movie timescale and duration.
fn parse_mvhd(body: &[u8], movie: &mut Movie) -> Result<(), Error> {
    let mut r = Reader::new(body, "mvhd");
    let (version, _) = r.full_box()?;
    if version == 1 {
        r.skip(16)?; // creation_time, modification_time
        movie.timescale = r.u32()?;
        movie.duration = r.u64()?;
    } else {
        r.skip(8)?;
        movie.timescale = r.u32()?;
        movie.duration = r.u32()? as u64;
    }
    Ok(())
}

/// `mvex` (§8.8.1) with `mehd` (§8.8.2) and `trex` (§8.8.3).
fn parse_mvex(
    body: &[u8],
    movie: &mut Movie,
    trex: &mut Vec<(u32, TrackDefaults)>,
) -> Result<(), Error> {
    for child in children(body) {
        let (kind, body) = child?;
        match &kind {
            b"mehd" => {
                let mut r = Reader::new(body, "mehd");
                let (version, _) = r.full_box()?;
                movie.fragment_duration =
                    Some(if version == 1 { r.u64()? } else { r.u32()? as u64 });
            }
            b"trex" => {
                let mut r = Reader::new(body, "trex");
                r.full_box()?;
                let track_id = r.u32()?;
                let defaults = TrackDefaults {
                    description_index: r.u32()?,
                    duration: r.u32()?,
                    size: r.u32()?,
                    flags: r.u32()?,
                };
                trex.push((track_id, defaults));
            }
            _ => {}
        }
    }
    Ok(())
}

/// `trak` (§8.3.1).
fn parse_trak(body: &[u8]) -> Result<(Track, SampleTables), Error> {
    let mut track = Track {
        id: 0,
        kind: TrackKind::Other,
        handler: [0; 4],
        timescale: 0,
        duration: 0,
        language: *b"und",
        width: 0,
        height: 0,
        entries: Vec::new(),
        defaults: TrackDefaults::default(),
    };
    let mut tables = SampleTables::default();
    let mut saw_tkhd = false;
    for child in children(body) {
        let (kind, body) = child?;
        match &kind {
            b"tkhd" => {
                parse_tkhd(body, &mut track)?;
                saw_tkhd = true;
            }
            b"mdia" => parse_mdia(body, &mut track, &mut tables)?,
            _ => {}
        }
    }
    if !saw_tkhd {
        return Err(Error::Invalid("trak without tkhd"));
    }
    if track.timescale == 0 {
        return Err(Error::Invalid("track without a media timescale"));
    }
    Ok((track, tables))
}

/// `tkhd` (§8.3.2): track id and presentation size (16.16 fixed point).
fn parse_tkhd(body: &[u8], track: &mut Track) -> Result<(), Error> {
    let mut r = Reader::new(body, "tkhd");
    let (version, _) = r.full_box()?;
    if version == 1 {
        r.skip(16)?;
        track.id = r.u32()?;
        r.skip(4)?;
        r.skip(8)?; // duration in movie timescale; mdhd's is the useful one
    } else {
        r.skip(8)?;
        track.id = r.u32()?;
        r.skip(4)?;
        r.skip(4)?;
    }
    // reserved[2], layer, alternate_group, volume, reserved, matrix[9]
    r.skip(8 + 2 + 2 + 2 + 2 + 36)?;
    track.width = r.u32()? >> 16;
    track.height = r.u32()? >> 16;
    Ok(())
}

/// `mdia` (§8.4.1) with `mdhd`, `hdlr` and `minf`.
fn parse_mdia(body: &[u8], track: &mut Track, tables: &mut SampleTables) -> Result<(), Error> {
    // hdlr must be known before the sample descriptions are parsed, since it
    // decides between the visual and audio sample entry layouts.
    let mut minf = None;
    for child in children(body) {
        let (kind, body) = child?;
        match &kind {
            b"mdhd" => parse_mdhd(body, track)?,
            b"hdlr" => {
                let mut r = Reader::new(body, "hdlr");
                r.full_box()?;
                r.skip(4)?; // pre_defined
                track.handler = r.fourcc()?;
                track.kind = match &track.handler {
                    b"vide" => TrackKind::Video,
                    b"soun" => TrackKind::Audio,
                    _ => TrackKind::Other,
                };
            }
            b"minf" => minf = Some(body),
            _ => {}
        }
    }
    if let Some(minf) = minf {
        for child in children(minf) {
            let (kind, body) = child?;
            if &kind == b"stbl" {
                parse_stbl(body, track, tables)?;
            }
        }
    }
    Ok(())
}

/// `mdhd` (§8.4.2): media timescale, duration and ISO-639-2/T language
/// packed as three 5-bit letters offset by 0x60.
fn parse_mdhd(body: &[u8], track: &mut Track) -> Result<(), Error> {
    let mut r = Reader::new(body, "mdhd");
    let (version, _) = r.full_box()?;
    if version == 1 {
        r.skip(16)?;
        track.timescale = r.u32()?;
        track.duration = r.u64()?;
    } else {
        r.skip(8)?;
        track.timescale = r.u32()?;
        track.duration = r.u32()? as u64;
    }
    let lang = r.u16()?;
    if lang != 0 {
        track.language = [
            (((lang >> 10) & 0x1f) as u8).wrapping_add(0x60),
            (((lang >> 5) & 0x1f) as u8).wrapping_add(0x60),
            ((lang & 0x1f) as u8).wrapping_add(0x60),
        ];
    }
    Ok(())
}

/// `stbl` (§8.5.1) and the tables in it.
fn parse_stbl(body: &[u8], track: &mut Track, t: &mut SampleTables) -> Result<(), Error> {
    for child in children(body) {
        let (kind, body) = child?;
        match &kind {
            b"stsd" => track.entries = parse_stsd(body, track.kind)?,
            b"stts" => {
                // §8.6.1.2 decoding time to sample.
                let mut r = Reader::new(body, "stts");
                r.full_box()?;
                let n = r.u32()?;
                r.check_entries(n, 8)?;
                t.stts = (0..n).map(|_| Ok((r.u32()?, r.u32()?))).collect::<Result<_, Error>>()?;
            }
            b"ctts" => {
                // §8.6.1.3 composition offsets: unsigned in version 0,
                // signed in version 1.
                let mut r = Reader::new(body, "ctts");
                let (version, _) = r.full_box()?;
                let n = r.u32()?;
                r.check_entries(n, 8)?;
                t.ctts = (0..n)
                    .map(|_| {
                        let count = r.u32()?;
                        let off = if version == 0 { r.u32()? as i64 } else { r.i32()? as i64 };
                        Ok((count, off))
                    })
                    .collect::<Result<_, Error>>()?;
            }
            b"stsz" => {
                // §8.7.3.2 sample sizes.
                let mut r = Reader::new(body, "stsz");
                r.full_box()?;
                t.constant_size = r.u32()?;
                t.sample_count = r.u32()?;
                if t.constant_size == 0 {
                    r.check_entries(t.sample_count, 4)?;
                    t.sizes = (0..t.sample_count).map(|_| r.u32()).collect::<Result<_, Error>>()?;
                }
            }
            b"stz2" => {
                // §8.7.3.3 compact sample sizes: 4, 8 or 16 bits each.
                let mut r = Reader::new(body, "stz2");
                r.full_box()?;
                r.skip(3)?;
                let field_size = r.u8()?;
                let n = r.u32()?;
                let bits = match field_size {
                    4 | 8 | 16 => field_size as u64,
                    _ => return Err(Error::Invalid("stz2 field size not 4, 8 or 16")),
                };
                let bytes = (n as u64 * bits).div_ceil(8);
                if bytes > r.remaining() as u64 {
                    return Err(Error::Truncated("stz2"));
                }
                let data = r.bytes(bytes as usize)?;
                t.constant_size = 0;
                t.sample_count = n;
                t.sizes = (0..n as usize)
                    .map(|i| match field_size {
                        4 => {
                            let b = data[i / 2];
                            (if i % 2 == 0 { b >> 4 } else { b & 0xf }) as u32
                        }
                        8 => data[i] as u32,
                        _ => u16::from_be_bytes([data[2 * i], data[2 * i + 1]]) as u32,
                    })
                    .collect();
            }
            b"stsc" => {
                // §8.7.4 sample to chunk.
                let mut r = Reader::new(body, "stsc");
                r.full_box()?;
                let n = r.u32()?;
                r.check_entries(n, 12)?;
                t.stsc = (0..n)
                    .map(|_| Ok((r.u32()?, r.u32()?, r.u32()?)))
                    .collect::<Result<_, Error>>()?;
            }
            b"stco" => {
                // §8.7.5 chunk offsets, 32-bit.
                let mut r = Reader::new(body, "stco");
                r.full_box()?;
                let n = r.u32()?;
                r.check_entries(n, 4)?;
                t.chunk_offsets =
                    (0..n).map(|_| Ok(r.u32()? as u64)).collect::<Result<_, Error>>()?;
            }
            b"co64" => {
                let mut r = Reader::new(body, "co64");
                r.full_box()?;
                let n = r.u32()?;
                r.check_entries(n, 8)?;
                t.chunk_offsets = (0..n).map(|_| r.u64()).collect::<Result<_, Error>>()?;
            }
            b"stss" => {
                // §8.6.2 sync samples.
                let mut r = Reader::new(body, "stss");
                r.full_box()?;
                let n = r.u32()?;
                r.check_entries(n, 4)?;
                t.stss = Some((0..n).map(|_| r.u32()).collect::<Result<_, Error>>()?);
            }
            _ => {}
        }
    }
    Ok(())
}

/// `stsd` (§8.5.2): the sample entries.
fn parse_stsd(body: &[u8], kind: TrackKind) -> Result<Vec<SampleEntry>, Error> {
    let mut r = Reader::new(body, "stsd");
    r.full_box()?;
    let count = r.u32()?;
    let mut entries = Vec::new();
    for child in children(r.rest()).take(count as usize) {
        let (fourcc, body) = child?;
        entries.push(parse_sample_entry(fourcc, body, kind)?);
    }
    Ok(entries)
}

/// Maps a sample entry type to a codec.
fn codec_of(fourcc: &[u8; 4]) -> Codec {
    match fourcc {
        b"avc1" | b"avc3" => Codec::Avc,
        b"hvc1" | b"hev1" => Codec::Hevc,
        b"vp08" => Codec::Vp8,
        b"vp09" => Codec::Vp9,
        b"av01" => Codec::Av1,
        b"Opus" => Codec::Opus,
        b"mp4a" => Codec::Mp4a,
        b"fLaC" => Codec::Flac,
        _ => Codec::Other,
    }
}

/// Codec configuration boxes we keep as raw bytes for the decoders.
const CONFIG_BOXES: [&[u8; 4]; 7] = [b"avcC", b"hvcC", b"vpcC", b"av1C", b"dOps", b"esds", b"dfLa"];

/// Parses one sample entry: the common `SampleEntry` fields (§8.5.2.2), then
/// `VisualSampleEntry` (§12.1.3) or `AudioSampleEntry` (§12.2.3), then child
/// boxes, of which the codec configuration box is kept.
fn parse_sample_entry(fourcc: [u8; 4], body: &[u8], track_kind: TrackKind) -> Result<SampleEntry, Error> {
    let codec = codec_of(&fourcc);
    let layout = match codec {
        Codec::Avc | Codec::Hevc | Codec::Vp8 | Codec::Vp9 | Codec::Av1 => TrackKind::Video,
        Codec::Opus | Codec::Mp4a | Codec::Flac => TrackKind::Audio,
        Codec::Other => track_kind,
    };
    let mut entry = SampleEntry { fourcc, codec, video: None, audio: None, config: None };
    let mut r = Reader::new(body, "sample entry");
    let rest = match layout {
        TrackKind::Video => {
            r.skip(6 + 2)?; // reserved, data_reference_index
            r.skip(2 + 2 + 12)?; // pre_defined, reserved, pre_defined[3]
            let width = r.u16()?;
            let height = r.u16()?;
            // horiz/vert resolution, reserved, frame_count, compressorname,
            // depth, pre_defined
            r.skip(4 + 4 + 4 + 2 + 32 + 2 + 2)?;
            entry.video = Some(VideoInfo { width, height });
            r.rest()
        }
        TrackKind::Audio => {
            r.skip(6 + 2)?; // reserved, data_reference_index
            // ISO says reserved[2] here; QuickTime puts a version in the
            // first 16 bits, which changes the size of the entry.
            let qt_version = r.u16()?;
            r.skip(6)?;
            let mut channels = r.u16()?;
            let sample_size = r.u16()?;
            r.skip(4)?; // pre_defined, reserved
            let mut sample_rate = r.u32()? >> 16; // 16.16 fixed point
            match qt_version {
                1 => r.skip(16)?,
                2 => {
                    // QuickTime sound description v2: the real values follow.
                    r.skip(4)?; // sizeOfStructOnly
                    let rate = f64::from_bits(r.u64()?);
                    if rate.is_finite() && rate >= 0.0 && rate <= u32::MAX as f64 {
                        sample_rate = rate as u32;
                    }
                    channels = r.u32()?.min(u16::MAX as u32) as u16;
                    r.skip(20)?;
                }
                _ => {}
            }
            entry.audio = Some(AudioInfo { channels, sample_size, sample_rate });
            r.rest()
        }
        // Text, metadata, hint... entries have layouts we do not need.
        TrackKind::Other => return Ok(entry),
    };
    for child in children(rest) {
        let (kind, body) = child?;
        if entry.config.is_none() && CONFIG_BOXES.contains(&&kind) {
            entry.config = Some(CodecConfig { fourcc: kind, data: body.to_vec() });
        }
    }
    Ok(entry)
}

/// Expands a track's sample tables into its sample list (offsets in the file,
/// sizes, timing, sync flags), following §8.7.4: chunks are numbered from 1,
/// each `stsc` run applies until the next run's `first_chunk`, and samples in a
/// chunk are stored back to back. Returns the samples and the decode time just
/// after the last one.
pub(super) fn build_samples(track: &Track, t: &SampleTables) -> Result<(Vec<PendingSample>, u64), Error> {
    let count = t.sample_count;
    if count == 0 {
        return Ok((Vec::new(), 0));
    }
    if count as usize > MAX_SAMPLES {
        return Err(Error::Unsupported("too many samples in one track"));
    }
    if t.stsc.is_empty() || t.stsc[0].0 != 1 {
        return Err(Error::Invalid("stsc must start at chunk 1"));
    }
    // Count what the chunks can hold before allocating anything, so a
    // corrupt sample count is rejected cheaply.
    let mut covered = 0u64;
    let mut stsc_i = 0usize;
    for ci in 0..t.chunk_offsets.len() {
        let chunk_no = ci as u64 + 1;
        while stsc_i + 1 < t.stsc.len() && t.stsc[stsc_i + 1].0 as u64 <= chunk_no {
            stsc_i += 1;
        }
        covered = covered.saturating_add(t.stsc[stsc_i].1 as u64);
        if covered >= count as u64 {
            break;
        }
    }
    if covered < count as u64 {
        return Err(Error::Invalid("chunks hold fewer samples than stsz lists"));
    }
    let mut out = Vec::with_capacity(count as usize);
    stsc_i = 0;
    let mut n = 0u32;
    'chunks: for (ci, &chunk_off) in t.chunk_offsets.iter().enumerate() {
        let chunk_no = ci as u64 + 1;
        while stsc_i + 1 < t.stsc.len() && t.stsc[stsc_i + 1].0 as u64 <= chunk_no {
            stsc_i += 1;
        }
        let (_, per_chunk, desc) = t.stsc[stsc_i];
        let mut off = chunk_off;
        for _ in 0..per_chunk {
            if n >= count {
                break 'chunks;
            }
            let size = if t.constant_size != 0 { t.constant_size } else { t.sizes[n as usize] };
            out.push(PendingSample {
                track_id: track.id,
                offset: off,
                size,
                dts: 0,
                pts: 0,
                duration: 0,
                keyframe: true,
                description_index: desc,
            });
            off = off.checked_add(size as u64).ok_or(Error::Invalid("chunk offset overflow"))?;
            n += 1;
        }
    }

    // Decode times from stts, composition offsets from ctts.
    let mut stts = t.stts.iter().copied();
    let (mut left, mut delta) = stts.next().unwrap_or((u32::MAX, 0));
    let mut ctts = t.ctts.iter().copied();
    let (mut cleft, mut coff) = ctts.next().unwrap_or((u32::MAX, 0));
    let mut stss_i = 0usize;
    let mut dts = 0u64;
    for (i, s) in out.iter_mut().enumerate() {
        while left == 0 {
            (left, delta) = stts.next().unwrap_or((u32::MAX, 0));
        }
        while cleft == 0 {
            (cleft, coff) = ctts.next().unwrap_or((u32::MAX, 0));
        }
        s.dts = dts;
        s.duration = delta;
        s.pts = pts_of(dts, coff)?;
        if let Some(sync) = &t.stss {
            let number = i as u32 + 1;
            while stss_i < sync.len() && sync[stss_i] < number {
                stss_i += 1;
            }
            s.keyframe = stss_i < sync.len() && sync[stss_i] == number;
        }
        dts = dts.checked_add(delta as u64).ok_or(Error::Invalid("decode time overflow"))?;
        left -= 1;
        cleft -= 1;
    }
    Ok((out, dts))
}

/// Presentation time = decode time + composition offset (§8.6.1.1).
pub(super) fn pts_of(dts: u64, offset: i64) -> Result<i64, Error> {
    i64::try_from(dts)
        .ok()
        .and_then(|d| d.checked_add(offset))
        .ok_or(Error::Invalid("presentation time overflow"))
}
