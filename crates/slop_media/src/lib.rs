//! Audio and video: container demuxers and codecs, written from scratch for
//! SlopBrowse (see docs/video-plan.md). Each format lives in a module of its
//! own; they do not depend on each other.

/// WebM/Matroska demuxer: EBML parsing, tracks, cues and frames.
pub mod webm;
/// ISO BMFF / MP4 demuxer, plain and fragmented (ISO/IEC 14496-12).
pub mod mp4;
/// VP8 video decoder, key and inter frames (RFC 6386).
pub mod vp8;
/// VP9 video decoder (profile 0: key, intra-only and inter frames).
pub mod vp9;
/// Opus audio decoder (RFC 6716, RFC 7845): SILK, hybrid and CELT.
pub mod opus;
/// Ogg page reader, packet reassembly and page writer (RFC 3533).
pub mod ogg;
/// Vorbis I audio decoder.
pub mod vorbis;
/// The interface to decoders this crate does not have (H.264, AAC).
pub mod codec;
