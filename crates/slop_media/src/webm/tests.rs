//! Tests for the WebM demuxer. Every fixture is assembled here, byte by
//! byte, with a tiny EBML writer; nothing is downloaded.

use super::block::parse_block;
use super::ebml::{read_id, read_size, read_vint, sint};
use super::*;

// ---------------------------------------------------------------------------
// A minimal EBML writer, for tests only.

/// Element ID bytes: the ID's big-endian bytes without leading zeros
/// (the marker bit is already part of the ID).
fn id_bytes(id: u32) -> Vec<u8> {
    let b = id.to_be_bytes();
    let skip = b.iter().take_while(|&&x| x == 0).count();
    b[skip..].to_vec()
}

/// Shortest variable-size integer for `n` (avoiding the all-ones value,
/// which would mean "unknown").
fn vint(n: u64) -> Vec<u8> {
    let len = (1..=8)
        .find(|&l| n < (1u64 << (7 * l)) - 1)
        .expect("value fits");
    vint_len(n, len)
}

/// Variable-size integer of a forced length.
fn vint_len(n: u64, len: usize) -> Vec<u8> {
    let raw = n | (1u64 << (7 * len));
    raw.to_be_bytes()[8 - len..].to_vec()
}

fn el(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = id_bytes(id);
    out.extend(vint(payload.len() as u64));
    out.extend_from_slice(payload);
    out
}

/// Header of an element with unknown size (1-byte 0xFF).
fn el_unknown(id: u32) -> Vec<u8> {
    let mut out = id_bytes(id);
    out.push(0xFF);
    out
}

fn uint_el(id: u32, v: u64) -> Vec<u8> {
    let b = v.to_be_bytes();
    let skip = b.iter().take_while(|&&x| x == 0).count().min(7);
    el(id, &b[skip..])
}

fn float_el(id: u32, v: f64) -> Vec<u8> {
    el(id, &v.to_be_bytes())
}

fn str_el(id: u32, s: &str) -> Vec<u8> {
    el(id, s.as_bytes())
}

fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
    parts.concat()
}

/// Block payload: track, relative timestamp, flags, then body.
fn block_payload(track: u64, ts: i16, flags: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vint(track);
    out.extend(ts.to_be_bytes());
    out.push(flags);
    out.extend_from_slice(body);
    out
}

fn simple_block(track: u64, ts: i16, flags: u8, body: &[u8]) -> Vec<u8> {
    el(id::SIMPLE_BLOCK, &block_payload(track, ts, flags, body))
}

fn ebml_header(doc_type: &str) -> Vec<u8> {
    el(
        id::EBML,
        &cat(&[
            uint_el(0x4286, 1), // EBMLVersion
            uint_el(id::EBML_READ_VERSION, 1),
            uint_el(0x42F2, 4), // EBMLMaxIDLength
            uint_el(0x42F3, 8), // EBMLMaxSizeLength
            str_el(id::DOC_TYPE, doc_type),
            uint_el(id::DOC_TYPE_VERSION, 4),
            uint_el(id::DOC_TYPE_READ_VERSION, 2),
        ]),
    )
}

fn info() -> Vec<u8> {
    el(
        id::INFO,
        &cat(&[
            uint_el(id::TIMESTAMP_SCALE, 1_000_000),
            float_el(id::DURATION, 2500.0),
            str_el(id::TITLE, "test"),
            str_el(id::MUXING_APP, "hand"),
        ]),
    )
}

const OPUS_HEAD: &[u8] = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00";

fn tracks() -> Vec<u8> {
    let video = el(
        id::TRACK_ENTRY,
        &cat(&[
            uint_el(id::TRACK_NUMBER, 1),
            uint_el(id::TRACK_UID, 0x1234),
            uint_el(id::TRACK_TYPE, 1),
            str_el(id::CODEC_ID, "V_VP9"),
            el(
                id::VIDEO,
                &cat(&[
                    uint_el(id::PIXEL_WIDTH, 640),
                    uint_el(id::PIXEL_HEIGHT, 360),
                    uint_el(id::DISPLAY_WIDTH, 640),
                    uint_el(id::DISPLAY_HEIGHT, 360),
                ]),
            ),
        ]),
    );
    let audio = el(
        id::TRACK_ENTRY,
        &cat(&[
            uint_el(id::TRACK_NUMBER, 2),
            uint_el(id::TRACK_TYPE, 2),
            str_el(id::CODEC_ID, "A_OPUS"),
            el(id::CODEC_PRIVATE, OPUS_HEAD),
            uint_el(id::DEFAULT_DURATION, 20_000_000),
            uint_el(id::CODEC_DELAY, 6_500_000),
            uint_el(id::SEEK_PRE_ROLL, 80_000_000),
            str_el(id::LANGUAGE, "und"),
            el(
                id::AUDIO,
                &cat(&[
                    float_el(id::SAMPLING_FREQUENCY, 48000.0),
                    uint_el(id::CHANNELS, 2),
                ]),
            ),
        ]),
    );
    el(id::TRACKS, &cat(&[video, audio]))
}

/// Xiph lacing body for frames: count-1, then all sizes but the last as
/// runs of 255s.
fn xiph_body(frames: &[&[u8]]) -> Vec<u8> {
    let mut out = vec![(frames.len() - 1) as u8];
    for f in &frames[..frames.len() - 1] {
        let mut n = f.len();
        while n >= 255 {
            out.push(255);
            n -= 255;
        }
        out.push(n as u8);
    }
    for f in frames {
        out.extend_from_slice(f);
    }
    out
}

/// EBML lacing body: first size unsigned, then signed differences.
fn ebml_lace_body(frames: &[&[u8]]) -> Vec<u8> {
    let mut out = vec![(frames.len() - 1) as u8];
    let n = frames.len();
    if n > 1 {
        out.extend(vint(frames[0].len() as u64));
        for i in 1..n - 1 {
            let diff = frames[i].len() as i64 - frames[i - 1].len() as i64;
            // Two-byte signed vint: bias 2^13 - 1.
            out.extend(vint_len((diff + 8191) as u64, 2));
        }
    }
    for f in frames {
        out.extend_from_slice(f);
    }
    out
}

fn fixed_body(frames: &[&[u8]]) -> Vec<u8> {
    let mut out = vec![(frames.len() - 1) as u8];
    for f in frames {
        out.extend_from_slice(f);
    }
    out
}

fn big_frame() -> Vec<u8> {
    (0..300u32).map(|i| i as u8).collect()
}

/// The clusters of the main fixture, with their timestamps.
fn clusters() -> Vec<Vec<u8>> {
    let big = big_frame();
    let c1 = cat(&[
        uint_el(id::TIMESTAMP, 0),
        simple_block(1, 0, 0x80, b"key0"),
        // Xiph-laced audio: sizes 300 (needs a 255 run), 2, and 1.
        simple_block(2, 0, 0x80 | 0x02, &xiph_body(&[&big, b"ab", b"c"])),
        el(id::VOID, &[0; 5]),
        simple_block(1, 33, 0x01, b"inter1"),
    ]);
    let c2 = cat(&[
        uint_el(id::TIMESTAMP, 1000),
        // BlockGroup with ReferenceBlock: not a keyframe.
        el(
            id::BLOCK_GROUP,
            &cat(&[
                el(id::BLOCK, &block_payload(1, 33, 0, b"group1")),
                uint_el(id::BLOCK_DURATION, 33),
                el(id::REFERENCE_BLOCK, &[0xDF]), // -33
            ]),
        ),
        // BlockGroup without ReferenceBlock: a keyframe; DiscardPadding.
        el(
            id::BLOCK_GROUP,
            &cat(&[
                el(id::BLOCK, &block_payload(2, 40, 0, b"opus-last")),
                el(id::DISCARD_PADDING, &[0x01, 0x00]),
            ]),
        ),
        // EBML-laced audio: sizes 5, 8, 3, 6.
        simple_block(
            2,
            100,
            0x80 | 0x06,
            &ebml_lace_body(&[b"aaaaa", b"bbbbbbbb", b"ccc", b"dddddd"]),
        ),
        // Fixed-size lacing: two 4-byte frames.
        simple_block(2, 200, 0x80 | 0x04, &fixed_body(&[b"1111", b"2222"])),
        // Negative relative timestamp, invisible flag.
        simple_block(1, -5, 0x08, b"neg"),
    ]);
    vec![c1, c2]
}

fn cues(cluster_positions: &[u64]) -> Vec<u8> {
    el(
        id::CUES,
        &cat(&[
            el(
                id::CUE_POINT,
                &cat(&[
                    uint_el(id::CUE_TIME, 0),
                    el(
                        id::CUE_TRACK_POSITIONS,
                        &cat(&[
                            uint_el(id::CUE_TRACK, 1),
                            uint_el(id::CUE_CLUSTER_POSITION, cluster_positions[0]),
                            uint_el(id::CUE_RELATIVE_POSITION, 3),
                        ]),
                    ),
                ]),
            ),
            el(
                id::CUE_POINT,
                &cat(&[
                    uint_el(id::CUE_TIME, 1000),
                    el(
                        id::CUE_TRACK_POSITIONS,
                        &cat(&[
                            uint_el(id::CUE_TRACK, 1),
                            uint_el(id::CUE_CLUSTER_POSITION, cluster_positions[1]),
                            uint_el(id::CUE_BLOCK_NUMBER, 1),
                            uint_el(id::CUE_DURATION, 33),
                        ]),
                    ),
                ]),
            ),
        ]),
    )
}

/// A complete file with known sizes everywhere, as a seekable muxer writes
/// it. Returns the bytes, the expected cluster positions (relative to the
/// Segment data) and the absolute offset of the Segment data.
fn known_size_file() -> (Vec<u8>, Vec<u64>, u64) {
    let head = cat(&[
        el(id::SEEK_HEAD, &[0xEC, 0x81, 0x00]), // contains a Void; skipped
        el(id::VOID, &[0; 3]),
        info(),
        tracks(),
    ]);
    let cl: Vec<Vec<u8>> = clusters()
        .into_iter()
        .map(|c| el(id::CLUSTER, &c))
        .collect();
    let p0 = head.len() as u64;
    let p1 = p0 + cl[0].len() as u64;
    let body = cat(&[head, cl[0].clone(), cl[1].clone(), cues(&[p0, p1])]);
    let file = cat(&[ebml_header("webm"), el(id::SEGMENT, &body)]);
    let seg_offset = (file.len() - body.len()) as u64;
    (file, vec![p0, p1], seg_offset)
}

/// The same content as a live stream: Segment and Clusters of unknown
/// size, no Cues.
fn live_file() -> Vec<u8> {
    let mut parts = vec![
        ebml_header("webm"),
        el_unknown(id::SEGMENT),
        info(),
        tracks(),
    ];
    for c in clusters() {
        parts.push(el_unknown(id::CLUSTER));
        parts.push(c);
    }
    cat(&parts)
}

/// What the main fixture should demux to: (track, timestamp ms, keyframe,
/// data).
fn expected_frames() -> Vec<(u64, i64, bool, Vec<u8>)> {
    let ms = 1_000_000i64;
    vec![
        (1, 0, true, b"key0".to_vec()),
        (2, 0, true, big_frame()),
        (2, 20 * ms, true, b"ab".to_vec()),
        (2, 40 * ms, true, b"c".to_vec()),
        (1, 33 * ms, false, b"inter1".to_vec()),
        (1, 1033 * ms, false, b"group1".to_vec()),
        (2, 1040 * ms, true, b"opus-last".to_vec()),
        (2, 1100 * ms, true, b"aaaaa".to_vec()),
        (2, 1120 * ms, true, b"bbbbbbbb".to_vec()),
        (2, 1140 * ms, true, b"ccc".to_vec()),
        (2, 1160 * ms, true, b"dddddd".to_vec()),
        (2, 1200 * ms, true, b"1111".to_vec()),
        (2, 1220 * ms, true, b"2222".to_vec()),
        (1, 995 * ms, false, b"neg".to_vec()),
    ]
}

fn summary(frames: &[Frame]) -> Vec<(u64, i64, bool, Vec<u8>)> {
    frames
        .iter()
        .map(|f| (f.track, f.timestamp_ns, f.keyframe, f.data.clone()))
        .collect()
}

/// Tiny deterministic generator for chunk sizes.
fn lcg(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *state >> 33
}

// ---------------------------------------------------------------------------
// EBML primitives.

#[test]
fn vint_lengths_and_values() {
    assert_eq!(read_vint(&[0x81]).unwrap().unwrap().value, 1);
    assert_eq!(read_vint(&[0x40, 0x02]).unwrap().unwrap().value, 2);
    let v = read_vint(&[0x20, 0x00, 0x03]).unwrap().unwrap();
    assert_eq!((v.value, v.len), (3, 3));
    let v = read_vint(&[0x01, 0, 0, 0, 0, 0, 0, 0x2A]).unwrap().unwrap();
    assert_eq!((v.value, v.len), (42, 8));
    // Same value, different widths (RFC 8794 Section 4.4 allows padding).
    for len in 1..=8 {
        let v = read_vint(&vint_len(5, len)).unwrap().unwrap();
        assert_eq!((v.value, v.len), (5, len));
    }
    // Incomplete: wait for more data.
    assert_eq!(read_vint(&[]).unwrap(), None);
    assert_eq!(read_vint(&[0x10, 0x00]).unwrap(), None);
    // Leading zero byte: longer than 8 bytes.
    assert_eq!(read_vint(&[0x00, 0x81]), Err(WebmError::InvalidVint));
}

#[test]
fn unknown_sizes_of_every_length() {
    for len in 1..=8 {
        let all_ones = (1u64 << (7 * len)) - 1;
        let bytes = vint_len(all_ones, len);
        assert_eq!(read_size(&bytes).unwrap(), Some((None, len)), "len {len}");
        // One less is a known size.
        let bytes = vint_len(all_ones - 1, len);
        assert_eq!(read_size(&bytes).unwrap(), Some((Some(all_ones - 1), len)));
    }
}

#[test]
fn element_ids() {
    assert_eq!(
        read_id(&[0x1A, 0x45, 0xDF, 0xA3]).unwrap(),
        Some((id::EBML, 4))
    );
    assert_eq!(read_id(&[0xA3]).unwrap(), Some((id::SIMPLE_BLOCK, 1)));
    // All-ones and all-zeros data are reserved.
    assert_eq!(read_id(&[0xFF]), Err(WebmError::InvalidElementId));
    assert_eq!(read_id(&[0x80]), Err(WebmError::InvalidElementId));
    // Five-byte IDs exceed EBMLMaxIDLength.
    assert_eq!(
        read_id(&[0x08, 1, 2, 3, 4]),
        Err(WebmError::InvalidElementId)
    );
}

#[test]
fn signed_integers_sign_extend() {
    assert_eq!(sint(0, &[0xDF]), Ok(-33));
    assert_eq!(sint(0, &[0x7F]), Ok(127));
    assert_eq!(sint(0, &[0xFF, 0x00]), Ok(-256));
    assert_eq!(sint(0, &[]), Ok(0));
    assert_eq!(sint(0, &[0xFF; 8]), Ok(-1));
    assert!(sint(0, &[0; 9]).is_err());
}

// ---------------------------------------------------------------------------
// Blocks and lacing.

#[test]
fn block_header_fields() {
    let payload = block_payload(200, -2, 0x80, b"xyz");
    let b = parse_block(&payload).unwrap();
    assert_eq!((b.track, b.timestamp, b.flags), (200, -2, 0x80));
    assert_eq!(b.frames, vec![&b"xyz"[..]]);
}

#[test]
fn lacing_variants() {
    let big = big_frame();
    let x = block_payload(1, 0, 0x02, &xiph_body(&[&big, b"", b"q"]));
    let b = parse_block(&x).unwrap();
    assert_eq!(b.frames, vec![&big[..], &b""[..], &b"q"[..]]);

    let frames: [&[u8]; 3] = [b"0123456789", b"ab", b"long-frame-here"];
    let e = block_payload(1, 0, 0x06, &ebml_lace_body(&frames));
    assert_eq!(parse_block(&e).unwrap().frames, frames.to_vec());

    let f = block_payload(1, 0, 0x04, &fixed_body(&[b"aa", b"bb", b"cc"]));
    assert_eq!(
        parse_block(&f).unwrap().frames,
        vec![&b"aa"[..], &b"bb"[..], &b"cc"[..]]
    );

    // A single frame laced is fine too.
    let one = block_payload(1, 0, 0x06, &ebml_lace_body(&[b"solo"]));
    assert_eq!(parse_block(&one).unwrap().frames, vec![&b"solo"[..]]);
}

#[test]
fn malformed_lacing_is_an_error() {
    // Xiph size larger than the data.
    let x = block_payload(1, 0, 0x02, &[1, 200, b'a', b'b']);
    assert!(matches!(parse_block(&x), Err(WebmError::BadLacing(_))));
    // Xiph size run cut off.
    let x = block_payload(1, 0, 0x02, &[1, 255]);
    assert!(matches!(parse_block(&x), Err(WebmError::BadLacing(_))));
    // Fixed lacing with an uneven split.
    let f = block_payload(1, 0, 0x04, &[1, 1, 2, 3]);
    assert!(matches!(parse_block(&f), Err(WebmError::BadLacing(_))));
    // EBML lacing whose difference makes a size negative.
    let mut body = vec![2u8];
    body.extend(vint(1));
    body.extend(vint_len(8191 - 5, 2)); // -5
    body.extend_from_slice(b"abc");
    let e = block_payload(1, 0, 0x06, &body);
    assert!(matches!(parse_block(&e), Err(WebmError::BadLacing(_))));
    // Missing lace count.
    let e = block_payload(1, 0, 0x06, &[]);
    assert!(matches!(parse_block(&e), Err(WebmError::BadLacing(_))));
    // Truncated block header.
    assert!(matches!(
        parse_block(&[0x81, 0x00]),
        Err(WebmError::BadBlock(_))
    ));
    // Track number 0.
    assert!(matches!(
        parse_block(&[0x80, 0, 0, 0]),
        Err(WebmError::BadBlock(_))
    ));
}

// ---------------------------------------------------------------------------
// Whole files.

#[test]
fn parses_known_size_file() {
    let (file, positions, seg_offset) = known_size_file();
    let webm = parse(&file).unwrap();
    assert_eq!(webm.doc_type, "webm");
    assert_eq!(webm.info.timestamp_scale, 1_000_000);
    assert_eq!(webm.info.duration_ns, Some(2.5e9));
    assert_eq!(webm.info.title.as_deref(), Some("test"));
    assert_eq!(webm.info.muxing_app.as_deref(), Some("hand"));

    assert_eq!(webm.tracks.len(), 2);
    let v = &webm.tracks[0];
    assert_eq!(
        (v.number, v.kind, v.codec_id.as_str()),
        (1, TrackKind::Video, "V_VP9")
    );
    assert_eq!(v.uid, Some(0x1234));
    let video = v.video.as_ref().unwrap();
    assert_eq!((video.pixel_width, video.pixel_height), (640, 360));
    assert_eq!(video.display_width, Some(640));
    assert!(v.audio.is_none());

    let a = &webm.tracks[1];
    assert_eq!(
        (a.number, a.kind, a.codec_id.as_str()),
        (2, TrackKind::Audio, "A_OPUS")
    );
    assert_eq!(a.codec_private, OPUS_HEAD);
    assert_eq!(a.default_duration_ns, Some(20_000_000));
    assert_eq!(a.codec_delay_ns, 6_500_000);
    assert_eq!(a.seek_pre_roll_ns, 80_000_000);
    assert_eq!(a.language.as_deref(), Some("und"));
    let audio = a.audio.as_ref().unwrap();
    assert_eq!((audio.sampling_frequency, audio.channels), (48000.0, 2));

    assert_eq!(summary(&webm.frames), expected_frames());

    assert_eq!(webm.segment_data_offset, Some(seg_offset));

    assert_eq!(webm.cues.len(), 2);
    assert_eq!(webm.cues[0].time_ns, 0);
    assert_eq!(webm.cues[0].positions[0].cluster_position, positions[0]);
    assert_eq!(webm.cues[0].positions[0].relative_position, Some(3));
    assert_eq!(webm.cues[1].time_ns, 1_000_000_000);
    let p = &webm.cues[1].positions[0];
    assert_eq!((p.track, p.cluster_position), (1, positions[1]));
    assert_eq!((p.block_number, p.duration_ns), (Some(1), Some(33_000_000)));
    // The cue positions really point at Cluster elements.
    for pos in positions {
        let at = (seg_offset + pos) as usize;
        assert_eq!(&file[at..at + 4], &[0x1F, 0x43, 0xB6, 0x75]);
    }
}

#[test]
fn frame_details() {
    let (file, _, _) = known_size_file();
    let frames = parse(&file).unwrap().frames;
    // Audio frames take the track's DefaultDuration.
    assert_eq!(frames[1].duration_ns, Some(20_000_000));
    // Video track has no DefaultDuration...
    assert_eq!(frames[0].duration_ns, None);
    // ...but the BlockGroup gives BlockDuration (33 ticks = 33 ms).
    assert_eq!(frames[5].duration_ns, Some(33_000_000));
    // SimpleBlock discardable flag.
    assert!(frames[4].discardable);
    assert!(!frames[0].discardable);
    // DiscardPadding is in nanoseconds, unscaled.
    assert_eq!(frames[6].discard_padding_ns, Some(256));
    assert_eq!(frames[5].discard_padding_ns, None);
    // Invisible flag.
    assert!(frames[13].invisible);
    assert!(!frames[12].invisible);
}

#[test]
fn live_stream_with_unknown_sizes() {
    let webm = parse(&live_file()).unwrap();
    assert_eq!(webm.tracks.len(), 2);
    assert_eq!(summary(&webm.frames), expected_frames());
    assert!(webm.cues.is_empty());
}

#[test]
fn byte_by_byte_matches_whole_file() {
    for file in [known_size_file().0, live_file()] {
        let whole = parse(&file).unwrap();
        let mut d = Demuxer::new();
        let mut frames = Vec::new();
        for &b in &file {
            d.push(&[b]).unwrap();
            frames.extend(d.take_frames());
        }
        d.finish().unwrap();
        assert_eq!(frames, whole.frames);
        assert_eq!(d.tracks(), &whole.tracks[..]);
        assert_eq!(d.cues(), &whole.cues[..]);
    }
}

#[test]
fn random_chunks_match_whole_file() {
    let file = live_file();
    let whole = parse(&file).unwrap();
    let mut seed = 7u64;
    for _ in 0..50 {
        let mut d = Demuxer::new();
        let mut rest = &file[..];
        while !rest.is_empty() {
            let n = (lcg(&mut seed) as usize % 64 + 1).min(rest.len());
            d.push(&rest[..n]).unwrap();
            rest = &rest[n..];
        }
        d.finish().unwrap();
        assert_eq!(d.take_frames(), whole.frames);
    }
}

#[test]
fn frames_appear_as_soon_as_complete() {
    // MSE-style: the init segment first, then each cluster separately.
    let mut d = Demuxer::new();
    d.push(&cat(&[
        ebml_header("webm"),
        el_unknown(id::SEGMENT),
        info(),
        tracks(),
    ]))
    .unwrap();
    assert!(d.is_initialized());
    assert_eq!(d.tracks().len(), 2);
    assert_eq!(d.track(2).unwrap().codec_id, "A_OPUS");
    assert!(d.next_frame().is_none());

    let cl = clusters();
    d.push(&el_unknown(id::CLUSTER)).unwrap();
    d.push(&cl[0]).unwrap();
    let first: Vec<Frame> = std::iter::from_fn(|| d.next_frame()).collect();
    assert_eq!(first.len(), 5);
    d.push(&el(id::CLUSTER, &cl[1])).unwrap();
    assert_eq!(d.take_frames().len(), 9);
    d.finish().unwrap();
}

#[test]
fn second_init_segment_replaces_tracks() {
    let only_video = el(
        id::TRACKS,
        &el(
            id::TRACK_ENTRY,
            &cat(&[
                uint_el(id::TRACK_NUMBER, 1),
                uint_el(id::TRACK_TYPE, 1),
                str_el(id::CODEC_ID, "V_VP8"),
            ]),
        ),
    );
    let cl = clusters();
    let stream = cat(&[
        ebml_header("webm"),
        el_unknown(id::SEGMENT),
        info(),
        tracks(),
        el_unknown(id::CLUSTER),
        cl[0].clone(),
        // A new EBML header ends the unknown-size Cluster and Segment.
        ebml_header("matroska"),
        el_unknown(id::SEGMENT),
        only_video,
        el_unknown(id::CLUSTER),
        uint_el(id::TIMESTAMP, 5),
        simple_block(1, 0, 0x80, b"new"),
    ]);
    let webm = parse(&stream).unwrap();
    assert_eq!(webm.doc_type, "matroska");
    assert_eq!(webm.tracks.len(), 1);
    assert_eq!(webm.tracks[0].codec_id, "V_VP8");
    let last = webm.frames.last().unwrap();
    assert_eq!(
        (last.timestamp_ns, last.data.as_slice()),
        (5_000_000, &b"new"[..])
    );
}

#[test]
fn timestamp_scale_applies() {
    let stream = cat(&[
        ebml_header("webm"),
        el_unknown(id::SEGMENT),
        el(id::INFO, &uint_el(id::TIMESTAMP_SCALE, 1000)), // microseconds
        el_unknown(id::CLUSTER),
        uint_el(id::TIMESTAMP, 2_000_000),
        simple_block(9, 500, 0x80, b"x"),
    ]);
    let webm = parse(&stream).unwrap();
    assert_eq!(webm.info.duration_ns, None);
    // A block for a track that Tracks never described is still delivered.
    assert_eq!(webm.frames[0].track, 9);
    assert_eq!(webm.frames[0].timestamp_ns, 2_000_500_000);
}

#[test]
fn large_skipped_elements_are_not_buffered() {
    let mut d = Demuxer::new();
    d.push(&cat(&[ebml_header("webm"), el_unknown(id::SEGMENT)]))
        .unwrap();
    // An Attachments element announcing 10 MB, streamed in 64 KB pieces.
    let mut header = id_bytes(id::ATTACHMENTS);
    header.extend(vint(10 << 20));
    d.push(&header).unwrap();
    let piece = vec![0u8; 64 << 10];
    for _ in 0..160 {
        d.push(&piece).unwrap();
        assert!(d.buf.len() < 16, "skipped data must not be kept");
    }
    d.push(&cat(&[
        el_unknown(id::CLUSTER),
        uint_el(id::TIMESTAMP, 0),
        simple_block(1, 0, 0x80, b"k"),
    ]))
    .unwrap();
    assert_eq!(d.take_frames().len(), 1);
    d.finish().unwrap();
}

// ---------------------------------------------------------------------------
// Errors.

#[test]
fn truncated_file_is_an_error_but_keeps_frames() {
    let (file, _, _) = known_size_file();
    assert_eq!(
        parse(&file[..file.len() - 3]),
        Err(WebmError::UnexpectedEof)
    );
    let mut d = Demuxer::new();
    // Cut inside the Cues: every frame was already delivered.
    d.push(&file[..file.len() - 3]).unwrap();
    assert_eq!(d.take_frames().len(), expected_frames().len());
    assert_eq!(d.finish(), Err(WebmError::UnexpectedEof));
    // The demuxer stays failed.
    assert_eq!(d.push(&[0]), Err(WebmError::UnexpectedEof));
}

#[test]
fn rejects_other_doc_types() {
    let stream = ebml_header("notwebm");
    assert_eq!(
        parse(&stream),
        Err(WebmError::UnsupportedDocType(String::from("notwebm")))
    );
    let v2 = el(id::EBML, &uint_el(id::EBML_READ_VERSION, 2));
    assert_eq!(parse(&v2), Err(WebmError::UnsupportedVersion));
    // No EBML header at all.
    assert!(parse(&el(id::VOID, &[0])).is_err());
}

#[test]
fn rejects_malformed_structure() {
    let head = cat(&[ebml_header("webm"), el_unknown(id::SEGMENT)]);

    // Unknown size on an element that may not have one.
    let s = cat(&[head.clone(), el_unknown(id::INFO)]);
    assert_eq!(parse(&s), Err(WebmError::UnknownSizeNotAllowed(id::INFO)));

    // A child larger than its parent.
    let mut cluster = id_bytes(id::CLUSTER);
    cluster.extend(vint(4));
    let s = cat(&[head.clone(), cluster, uint_el(id::TIMESTAMP, 0x12345)]);
    assert_eq!(
        parse(&s),
        Err(WebmError::ElementOverflowsParent(id::TIMESTAMP))
    );

    // A block before the cluster timestamp.
    let s = cat(&[
        head.clone(),
        el_unknown(id::CLUSTER),
        simple_block(1, 0, 0x80, b"x"),
    ]);
    assert!(matches!(parse(&s), Err(WebmError::BadBlock(_))));

    // An absurdly large block.
    let mut sb = id_bytes(id::SIMPLE_BLOCK);
    sb.extend(vint(1 << 40));
    let s = cat(&[
        head.clone(),
        el_unknown(id::CLUSTER),
        uint_el(id::TIMESTAMP, 0),
        sb,
    ]);
    assert!(matches!(parse(&s), Err(WebmError::ElementTooLarge { .. })));

    // Garbage instead of an element ID.
    let s = cat(&[head.clone(), vec![0x00, 0x00]]);
    assert_eq!(parse(&s), Err(WebmError::InvalidVint));

    // TrackEntry without TrackNumber.
    let t = el(
        id::TRACKS,
        &el(id::TRACK_ENTRY, &str_el(id::CODEC_ID, "V_VP8")),
    );
    let s = cat(&[head.clone(), t]);
    assert!(matches!(parse(&s), Err(WebmError::BadElement { .. })));

    // BlockGroup without Block.
    let g = el(id::BLOCK_GROUP, &uint_el(id::BLOCK_DURATION, 1));
    let s = cat(&[
        head.clone(),
        el_unknown(id::CLUSTER),
        uint_el(id::TIMESTAMP, 0),
        g,
    ]);
    assert!(matches!(parse(&s), Err(WebmError::BadElement { .. })));

    // Child in a buffered master that overruns it.
    let bad_info = el(id::INFO, &[0x2A, 0xD7, 0xB1, 0x88, 0x00]);
    let s = cat(&[head.clone(), bad_info]);
    assert_eq!(
        parse(&s),
        Err(WebmError::ElementOverflowsParent(id::TIMESTAMP_SCALE))
    );

    // TimestampScale of zero.
    let s = cat(&[head, el(id::INFO, &uint_el(id::TIMESTAMP_SCALE, 0))]);
    assert!(matches!(parse(&s), Err(WebmError::BadElement { .. })));
}

#[test]
fn no_panic_on_mutated_input() {
    // Flip and truncate bytes all over the fixture: every outcome must be a
    // result, never a panic.
    let (file, _, _) = known_size_file();
    let mut seed = 99u64;
    for i in 0..2000 {
        let mut f = file.clone();
        let at = lcg(&mut seed) as usize % f.len();
        f[at] ^= (lcg(&mut seed) as u8) | 1;
        if i % 3 == 0 {
            f.truncate(lcg(&mut seed) as usize % f.len());
        }
        let _ = parse(&f);
    }
}

#[test]
fn reset_parser_and_reappended_clusters() {
    // An MSE-style stream: the init segment of a file whose Segment has a
    // known size (room for the first Cluster only), then its Clusters
    // appended out of order and twice, which runs past that size, and a
    // partial element thrown away by a reset.
    let cl: Vec<Vec<u8>> = clusters().into_iter().map(|c| el(id::CLUSTER, &c)).collect();
    let body = cat(&[info(), tracks()]);
    let mut seg = id_bytes(id::SEGMENT);
    seg.extend(vint_len((body.len() + cl[0].len()) as u64, 8));
    let mut d = Demuxer::new();
    d.push(&cat(&[ebml_header("webm"), seg, body])).unwrap();
    assert!(d.is_initialized());
    d.forget_segment_size();
    let expected = expected_frames();
    let (first, second) = (&expected[..5], &expected[5..]);
    d.push(&cl[1]).unwrap();
    d.push(&cl[0]).unwrap();
    d.push(&cl[1]).unwrap();
    assert_eq!(summary(&d.take_frames()), [second, first, second].concat());
    // Half a Cluster, then an abort: the next Cluster parses from its start.
    d.push(&cl[1][..cl[1].len() / 2]).unwrap();
    d.take_frames();
    d.reset_parser();
    d.push(&cl[0]).unwrap();
    assert_eq!(summary(&d.take_frames()), first);
    // A reset clears a stuck error too.
    assert!(d.push(&[0, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());
    d.reset_parser();
    d.push(&cl[1]).unwrap();
    assert_eq!(summary(&d.take_frames()), second);
}