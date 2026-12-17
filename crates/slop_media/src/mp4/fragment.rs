//! Movie fragments: `moof` with `mfhd`, `traf`, `tfhd`, `tfdt` and `trun`
//! (ISO/IEC 14496-12 §8.8.4–§8.8.12).
//!
//! A fragment lists samples whose bytes live elsewhere (normally in the
//! `mdat` right after the `moof`). Each sample's position is a *base data
//! offset* plus a running offset, and its timing and flags come from the
//! first of these that is present: the `trun` per-sample field, the
//! `tfhd` default, the `trex` default from the init segment.

use super::movie::pts_of;
use super::reader::{Reader, children};
use super::{Error, PendingSample, Track};

/// Upper bound on samples in one `moof`. Real fragments hold a few seconds;
/// 2^18 samples is over an hour of 48 kHz AAC.
const MAX_FRAGMENT_SAMPLES: usize = 1 << 18;

/// Upper bound on samples in a `trun` with no per-sample fields whose
/// samples are empty. Such a run costs a few bytes of input whatever its
/// count and has no data to bound it; real streams never write one.
const MAX_EMPTY_RUN: usize = 1 << 10;

// tfhd flags (§8.8.7.1).
const TFHD_BASE_DATA_OFFSET: u32 = 0x00_0001;
const TFHD_SAMPLE_DESCRIPTION_INDEX: u32 = 0x00_0002;
const TFHD_DEFAULT_DURATION: u32 = 0x00_0008;
const TFHD_DEFAULT_SIZE: u32 = 0x00_0010;
const TFHD_DEFAULT_FLAGS: u32 = 0x00_0020;
const TFHD_DEFAULT_BASE_IS_MOOF: u32 = 0x02_0000;

// trun flags (§8.8.8.1).
const TRUN_DATA_OFFSET: u32 = 0x00_0001;
const TRUN_FIRST_SAMPLE_FLAGS: u32 = 0x00_0004;
const TRUN_DURATION: u32 = 0x00_0100;
const TRUN_SIZE: u32 = 0x00_0200;
const TRUN_FLAGS: u32 = 0x00_0400;
const TRUN_COMPOSITION_OFFSET: u32 = 0x00_0800;

/// `sample_is_non_sync_sample` in the sample flags word (§8.8.3.1).
const SAMPLE_IS_NON_SYNC: u32 = 0x0001_0000;

/// Result of parsing one `moof`.
pub(super) struct Fragment {
    /// `mfhd` sequence number.
    pub sequence: u32,
    pub samples: Vec<PendingSample>,
}

/// Parses a `moof` payload. `moof_start` is the absolute stream offset of the
/// first byte of the `moof` box (its size field), the default base for data
/// offsets. `next_dts[i]` is the decode time following the last sample seen
/// on `tracks[i]`; it is used when a `traf` has no `tfdt` and is advanced past
/// the new samples.
pub(super) fn parse_moof(
    payload: &[u8],
    moof_start: u64,
    tracks: &[Track],
    next_dts: &mut [u64],
) -> Result<Fragment, Error> {
    let mut sequence = 0;
    let mut samples = Vec::new();
    // End of the previous traf's data: the implicit base of the next traf
    // when neither base-data-offset-present nor default-base-is-moof is set.
    let mut prev_traf_end: Option<u64> = None;
    for child in children(payload) {
        let (kind, body) = child?;
        match &kind {
            b"mfhd" => {
                let mut r = Reader::new(body, "mfhd");
                r.full_box()?;
                sequence = r.u32()?;
            }
            b"traf" => {
                let end = parse_traf(body, moof_start, prev_traf_end, tracks, next_dts, &mut samples)?;
                prev_traf_end = Some(end);
            }
            _ => {}
        }
    }
    Ok(Fragment { sequence, samples })
}

/// Parses one `traf` (§8.8.6), appending its samples. Returns the end offset
/// of its data.
fn parse_traf(
    body: &[u8],
    moof_start: u64,
    prev_traf_end: Option<u64>,
    tracks: &[Track],
    next_dts: &mut [u64],
    out: &mut Vec<PendingSample>,
) -> Result<u64, Error> {
    let mut tfhd = None;
    let mut tfdt = None;
    let mut truns = Vec::new();
    for child in children(body) {
        let (kind, body) = child?;
        match &kind {
            b"tfhd" => tfhd = Some(body),
            b"tfdt" => {
                // §8.8.12 track fragment decode time.
                let mut r = Reader::new(body, "tfdt");
                let (version, _) = r.full_box()?;
                tfdt = Some(if version == 1 { r.u64()? } else { r.u32()? as u64 });
            }
            b"trun" => truns.push(body),
            _ => {}
        }
    }
    let tfhd = tfhd.ok_or(Error::Invalid("traf without tfhd"))?;

    // tfhd (§8.8.7).
    let mut r = Reader::new(tfhd, "tfhd");
    let (_, flags) = r.full_box()?;
    let track_id = r.u32()?;
    let idx = tracks
        .iter()
        .position(|t| t.id == track_id)
        .ok_or(Error::Invalid("traf for a track not in moov"))?;
    let track = &tracks[idx];
    let base_data_offset = if flags & TFHD_BASE_DATA_OFFSET != 0 { Some(r.u64()?) } else { None };
    let description_index = if flags & TFHD_SAMPLE_DESCRIPTION_INDEX != 0 {
        r.u32()?
    } else {
        track.defaults.description_index
    };
    let default_duration =
        if flags & TFHD_DEFAULT_DURATION != 0 { r.u32()? } else { track.defaults.duration };
    let default_size = if flags & TFHD_DEFAULT_SIZE != 0 { r.u32()? } else { track.defaults.size };
    let default_flags = if flags & TFHD_DEFAULT_FLAGS != 0 { r.u32()? } else { track.defaults.flags };

    let base = match base_data_offset {
        Some(b) => b,
        None if flags & TFHD_DEFAULT_BASE_IS_MOOF != 0 => moof_start,
        None => prev_traf_end.unwrap_or(moof_start),
    };

    let mut dts = tfdt.unwrap_or(next_dts[idx]);
    let mut pos = base;
    for (n, trun) in truns.iter().enumerate() {
        // trun (§8.8.8).
        let mut r = Reader::new(trun, "trun");
        let (version, flags) = r.full_box()?;
        let count = r.u32()?;
        if flags & TRUN_DATA_OFFSET != 0 {
            let off = r.i32()? as i64;
            pos = base
                .checked_add_signed(off)
                .ok_or(Error::Invalid("trun data offset out of range"))?;
        } else if n == 0 {
            pos = base;
        }
        // Otherwise the data follows the previous trun's data.
        let first_flags = if flags & TRUN_FIRST_SAMPLE_FLAGS != 0 { Some(r.u32()?) } else { None };
        let per_sample = 4 * (flags & 0xf00).count_ones() as usize;
        if per_sample == 0 {
            if count as usize > MAX_FRAGMENT_SAMPLES {
                return Err(Error::Unsupported("too many samples in one trun"));
            }
            if default_size == 0 && count as usize > MAX_EMPTY_RUN {
                return Err(Error::Invalid("trun of many empty samples"));
            }
        } else {
            r.check_entries(count, per_sample)?;
        }
        if out.len() + count as usize > MAX_FRAGMENT_SAMPLES {
            return Err(Error::Unsupported("too many samples in one moof"));
        }
        for i in 0..count {
            let duration = if flags & TRUN_DURATION != 0 { r.u32()? } else { default_duration };
            let size = if flags & TRUN_SIZE != 0 { r.u32()? } else { default_size };
            let sample_flags = if flags & TRUN_FLAGS != 0 {
                r.u32()?
            } else if i == 0
                && let Some(f) = first_flags
            {
                f
            } else {
                default_flags
            };
            // Unsigned in version 0, signed in version 1.
            let cto = if flags & TRUN_COMPOSITION_OFFSET != 0 {
                if version == 0 { r.u32()? as i64 } else { r.i32()? as i64 }
            } else {
                0
            };
            out.push(PendingSample {
                track_id,
                offset: pos,
                size,
                dts,
                pts: pts_of(dts, cto)?,
                duration,
                keyframe: sample_flags & SAMPLE_IS_NON_SYNC == 0,
                description_index,
            });
            pos = pos.checked_add(size as u64).ok_or(Error::Invalid("sample offset overflow"))?;
            dts = dts.checked_add(duration as u64).ok_or(Error::Invalid("decode time overflow"))?;
        }
    }
    next_dts[idx] = dts;
    Ok(pos)
}
