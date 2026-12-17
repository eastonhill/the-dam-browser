//! Tests on hand-assembled boxes. The helpers below write boxes field by
//! field following ISO/IEC 14496-12, so each test reads like a small file
//! layout.

use super::*;

// ---- box writing helpers -------------------------------------------------

fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut v = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(kind);
    v.extend_from_slice(payload);
    v
}

fn full(kind: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut p = vec![version];
    p.extend_from_slice(&flags.to_be_bytes()[1..]);
    p.extend_from_slice(payload);
    bx(kind, &p)
}

fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

fn u16b(v: u16) -> [u8; 2] {
    v.to_be_bytes()
}

fn u32b(v: u32) -> [u8; 4] {
    v.to_be_bytes()
}

fn u64b(v: u64) -> [u8; 8] {
    v.to_be_bytes()
}

/// A u32 count followed by u32 fields.
fn table(rows: &[&[u32]]) -> Vec<u8> {
    let mut v = u32b(rows.len() as u32).to_vec();
    for row in rows {
        for x in *row {
            v.extend_from_slice(&u32b(*x));
        }
    }
    v
}

fn ftyp() -> Vec<u8> {
    bx(b"ftyp", &cat(&[b"iso6", &u32b(0), b"iso6", b"mp41"]))
}

fn mvhd(timescale: u32, duration: u32) -> Vec<u8> {
    let mut p = vec![0u8; 8];
    p.extend_from_slice(&u32b(timescale));
    p.extend_from_slice(&u32b(duration));
    p.extend_from_slice(&[0u8; 80]); // rate .. next_track_ID
    full(b"mvhd", 0, 0, &p)
}

fn tkhd(id: u32, width: u32, height: u32) -> Vec<u8> {
    let mut p = vec![0u8; 8];
    p.extend_from_slice(&u32b(id));
    p.extend_from_slice(&[0u8; 8]); // reserved, duration
    p.extend_from_slice(&[0u8; 52]); // reserved .. matrix
    p.extend_from_slice(&u32b(width << 16));
    p.extend_from_slice(&u32b(height << 16));
    full(b"tkhd", 0, 3, &p)
}

fn mdhd_v1(timescale: u32, duration: u64) -> Vec<u8> {
    let mut p = vec![0u8; 16];
    p.extend_from_slice(&u32b(timescale));
    p.extend_from_slice(&u64b(duration));
    // "eng": e=5, n=14, g=7
    p.extend_from_slice(&u16b((5 << 10) | (14 << 5) | 7));
    p.extend_from_slice(&[0, 0]);
    full(b"mdhd", 1, 0, &p)
}

fn hdlr(handler: &[u8; 4]) -> Vec<u8> {
    full(b"hdlr", 0, 0, &cat(&[&[0u8; 4], handler, &[0u8; 12], b"h\0"]))
}

fn video_entry(fourcc: &[u8; 4], w: u16, h: u16, config: &[u8]) -> Vec<u8> {
    let mut p = vec![0u8; 6];
    p.extend_from_slice(&u16b(1)); // data_reference_index
    p.extend_from_slice(&[0u8; 16]);
    p.extend_from_slice(&u16b(w));
    p.extend_from_slice(&u16b(h));
    p.extend_from_slice(&u32b(0x0048_0000));
    p.extend_from_slice(&u32b(0x0048_0000));
    p.extend_from_slice(&[0u8; 4]);
    p.extend_from_slice(&u16b(1));
    p.extend_from_slice(&[0u8; 32]);
    p.extend_from_slice(&u16b(0x18));
    p.extend_from_slice(&u16b(0xffff));
    p.extend_from_slice(&bx(b"pasp", &cat(&[&u32b(1), &u32b(1)])));
    p.extend_from_slice(config);
    bx(fourcc, &p)
}

fn audio_entry(fourcc: &[u8; 4], channels: u16, rate: u32, config: &[u8]) -> Vec<u8> {
    let mut p = vec![0u8; 6];
    p.extend_from_slice(&u16b(1));
    p.extend_from_slice(&[0u8; 8]);
    p.extend_from_slice(&u16b(channels));
    p.extend_from_slice(&u16b(16));
    p.extend_from_slice(&[0u8; 4]);
    p.extend_from_slice(&u32b(rate << 16));
    p.extend_from_slice(config);
    bx(fourcc, &p)
}

fn stsd(entries: &[Vec<u8>]) -> Vec<u8> {
    let mut p = u32b(entries.len() as u32).to_vec();
    for e in entries {
        p.extend_from_slice(e);
    }
    full(b"stsd", 0, 0, &p)
}

/// Empty sample tables, as in a fragmented init segment.
fn empty_tables() -> Vec<u8> {
    cat(&[
        &full(b"stts", 0, 0, &u32b(0)),
        &full(b"stsc", 0, 0, &u32b(0)),
        &full(b"stsz", 0, 0, &cat(&[&u32b(0), &u32b(0)])),
        &full(b"stco", 0, 0, &u32b(0)),
    ])
}

fn trak(id: u32, handler: &[u8; 4], timescale: u32, size: (u32, u32), stbl_children: &[u8]) -> Vec<u8> {
    let stbl = bx(b"stbl", stbl_children);
    let minf = bx(b"minf", &cat(&[&full(b"vmhd", 0, 1, &[0u8; 8]), &stbl]));
    let mdia = bx(b"mdia", &cat(&[&mdhd_v1(timescale, 0), &hdlr(handler), &minf]));
    bx(b"trak", &cat(&[&tkhd(id, size.0, size.1), &mdia]))
}

fn trex(id: u32, duration: u32, size: u32, flags: u32) -> Vec<u8> {
    full(b"trex", 0, 0, &cat(&[&u32b(id), &u32b(1), &u32b(duration), &u32b(size), &u32b(flags)]))
}

const AVCC: &[u8] = &[1, 0x64, 0, 0x1f, 0xff, 0xe0];
const DOPS: &[u8] = &[0, 2, 0x01, 0x38, 0, 0, 0xbb, 0x80, 0, 0, 0];

/// Init segment: video track 1 (avc1, 90 kHz) and audio track 2 (Opus,
/// 48 kHz), with trex defaults (duration 3000 / 960, size 6, flags 0).
fn init_segment() -> Vec<u8> {
    let video = trak(
        1,
        b"vide",
        90_000,
        (640, 360),
        &cat(&[&stsd(&[video_entry(b"avc1", 640, 360, &bx(b"avcC", AVCC))]), &empty_tables()]),
    );
    let audio = trak(
        2,
        b"soun",
        48_000,
        (0, 0),
        &cat(&[&stsd(&[audio_entry(b"Opus", 2, 48_000, &bx(b"dOps", DOPS))]), &empty_tables()]),
    );
    let mvex = bx(
        b"mvex",
        &cat(&[&full(b"mehd", 0, 0, &u32b(12345)), &trex(1, 3000, 6, 0), &trex(2, 960, 6, 0)]),
    );
    let moov = bx(b"moov", &cat(&[&mvhd(1000, 0), &video, &audio, &mvex]));
    cat(&[&ftyp(), &moov])
}

/// One `trun` sample: (duration, size, flags, composition offset).
type RunSample = (u32, u32, u32, i32);

fn trun(version: u8, flags: u32, data_offset: i32, first_flags: u32, samples: &[RunSample]) -> Vec<u8> {
    let mut p = u32b(samples.len() as u32).to_vec();
    if flags & 0x1 != 0 {
        p.extend_from_slice(&data_offset.to_be_bytes());
    }
    if flags & 0x4 != 0 {
        p.extend_from_slice(&u32b(first_flags));
    }
    for &(d, s, f, c) in samples {
        if flags & 0x100 != 0 {
            p.extend_from_slice(&u32b(d));
        }
        if flags & 0x200 != 0 {
            p.extend_from_slice(&u32b(s));
        }
        if flags & 0x400 != 0 {
            p.extend_from_slice(&u32b(f));
        }
        if flags & 0x800 != 0 {
            p.extend_from_slice(&c.to_be_bytes());
        }
    }
    full(b"trun", version, flags, &p)
}

fn tfdt(t: u64) -> Vec<u8> {
    full(b"tfdt", 1, 0, &u64b(t))
}

fn moof(seq: u32, trafs: &[Vec<u8>]) -> Vec<u8> {
    let mut p = full(b"mfhd", 0, 0, &u32b(seq));
    for t in trafs {
        p.extend_from_slice(t);
    }
    bx(b"moof", &p)
}

/// `n` bytes all equal to `tag`, so every sample's data is recognisable.
fn fill(tag: u8, n: u32) -> Vec<u8> {
    vec![tag; n as usize]
}

fn push_all(d: &mut Demuxer, data: &[u8]) -> Vec<Sample> {
    d.push(data).unwrap();
    d.take_samples()
}

// ---- init segment ---------------------------------------------------------

#[test]
fn init_segment_tracks() {
    let mut d = Demuxer::new();
    assert!(push_all(&mut d, &init_segment()).is_empty());
    assert!(d.has_init());
    let ft = d.file_type().unwrap();
    assert_eq!(&ft.major_brand, b"iso6");
    assert_eq!(ft.compatible_brands, vec![*b"iso6", *b"mp41"]);
    let movie = d.movie().unwrap();
    assert_eq!(movie.timescale, 1000);
    assert!(movie.fragmented);
    assert_eq!(movie.fragment_duration, Some(12345));

    let v = d.track(1).unwrap();
    assert_eq!(v.kind, TrackKind::Video);
    assert_eq!(v.codec(), Codec::Avc);
    assert_eq!(v.timescale, 90_000);
    assert_eq!(&v.language, b"eng");
    assert_eq!((v.width, v.height), (640, 360));
    assert_eq!(v.entry().unwrap().video, Some(VideoInfo { width: 640, height: 360 }));
    let cfg = v.config().unwrap();
    assert_eq!(&cfg.fourcc, b"avcC");
    assert_eq!(cfg.data, AVCC);
    assert_eq!(v.defaults, TrackDefaults { description_index: 1, duration: 3000, size: 6, flags: 0 });

    let a = d.track(2).unwrap();
    assert_eq!(a.kind, TrackKind::Audio);
    assert_eq!(a.codec(), Codec::Opus);
    assert_eq!(a.timescale, 48_000);
    assert_eq!(
        a.entry().unwrap().audio,
        Some(AudioInfo { channels: 2, sample_size: 16, sample_rate: 48_000 })
    );
    assert_eq!(a.config().unwrap().data, DOPS);
}

#[test]
fn other_codecs_and_configs() {
    let vpcc = full(b"vpcC", 1, 0, &[0, 10, 8, 0x10, 1, 1, 1, 0, 0]);
    let av1c = bx(b"av1C", &[0x81, 0x08, 0x0c, 0x00]);
    let esds = full(b"esds", 0, 0, &[3, 0x19, 0, 1, 0, 4, 0x11, 0x40]);
    let stbl = cat(&[
        &stsd(&[video_entry(b"vp09", 320, 240, &vpcc), video_entry(b"av01", 320, 240, &av1c)]),
        &empty_tables(),
    ]);
    let audio = cat(&[&stsd(&[audio_entry(b"mp4a", 1, 44_100, &esds)]), &empty_tables()]);
    let moov = bx(
        b"moov",
        &cat(&[&mvhd(1000, 0), &trak(1, b"vide", 1000, (320, 240), &stbl), &trak(2, b"soun", 44_100, (0, 0), &audio)]),
    );
    let (tracks, samples) = Demuxer::parse_all(&cat(&[&ftyp(), &moov])).unwrap();
    assert!(samples.is_empty());
    assert_eq!(tracks[0].entries.len(), 2);
    assert_eq!(tracks[0].codec(), Codec::Vp9);
    assert_eq!(&tracks[0].config().unwrap().fourcc, b"vpcC");
    // Full-box configs keep their version/flags.
    assert_eq!(tracks[0].config().unwrap().data[..4], [1, 0, 0, 0]);
    assert_eq!(tracks[0].entries[1].codec, Codec::Av1);
    assert_eq!(tracks[0].entries[1].config.as_ref().unwrap().data, [0x81, 0x08, 0x0c, 0x00]);
    assert_eq!(tracks[1].codec(), Codec::Mp4a);
    assert_eq!(tracks[1].entry().unwrap().audio.unwrap().sample_rate, 44_100);
    assert_eq!(tracks[1].config().unwrap().data.len(), 12);
}

#[test]
fn quicktime_v1_audio_entry() {
    // QuickTime sound description version 1: 16 extra bytes before children.
    let mut p = vec![0u8; 6];
    p.extend_from_slice(&u16b(1));
    p.extend_from_slice(&u16b(1)); // version 1
    p.extend_from_slice(&[0u8; 6]);
    p.extend_from_slice(&u16b(2));
    p.extend_from_slice(&u16b(16));
    p.extend_from_slice(&[0u8; 4]);
    p.extend_from_slice(&u32b(44_100 << 16));
    p.extend_from_slice(&[0u8; 16]);
    p.extend_from_slice(&full(b"esds", 0, 0, &[3, 0]));
    let entry = bx(b"mp4a", &p);
    let moov = bx(
        b"moov",
        &cat(&[&mvhd(1000, 0), &trak(1, b"soun", 44_100, (0, 0), &cat(&[&stsd(&[entry]), &empty_tables()]))]),
    );
    let (tracks, _) = Demuxer::parse_all(&moov).unwrap();
    let e = tracks[0].entry().unwrap();
    assert_eq!(e.audio.unwrap().channels, 2);
    assert_eq!(&e.config.as_ref().unwrap().fourcc, b"esds");
}

// ---- fragments ------------------------------------------------------------

/// Builds `moof` + `mdat` where the trun's data offset (relative to the moof
/// start, default-base-is-moof) points at the mdat payload. Returns the
/// bytes and the expected samples.
fn simple_fragment(seq: u32, track: u32, dts: Option<u64>, samples: &[RunSample], tag: u8) -> Vec<u8> {
    let build = |off: i32| {
        let mut traf = full(b"tfhd", 0, 0x02_0000, &u32b(track));
        if let Some(t) = dts {
            traf.extend_from_slice(&tfdt(t));
        }
        traf.extend_from_slice(&trun(1, 0x1 | 0x100 | 0x200 | 0x400 | 0x800, off, 0, samples));
        moof(seq, &[bx(b"traf", &traf)])
    };
    let len = build(0).len() as i32;
    let m = build(len + 8);
    let mut payload = Vec::new();
    for (i, s) in samples.iter().enumerate() {
        payload.extend(fill(tag + i as u8, s.1));
    }
    cat(&[&m, &bx(b"mdat", &payload)])
}

#[test]
fn fragment_basic_timing_and_flags() {
    let mut d = Demuxer::new();
    push_all(&mut d, &init_segment());
    let frag = simple_fragment(
        1,
        1,
        Some(9000),
        &[(3000, 4, 0x0200_0000, 3000), (3000, 2, 0x0101_0000, -3000), (3000, 3, 0x0101_0000, 0)],
        10,
    );
    let s = push_all(&mut d, &frag);
    assert_eq!(s.len(), 3);
    assert_eq!(d.last_fragment_sequence(), Some(1));
    assert_eq!((s[0].dts, s[0].pts, s[0].keyframe), (9000, 12000, true));
    assert_eq!((s[1].dts, s[1].pts, s[1].keyframe), (12000, 9000, false));
    assert_eq!((s[2].dts, s[2].pts, s[2].keyframe), (15000, 15000, false));
    assert_eq!(s[0].data, fill(10, 4));
    assert_eq!(s[1].data, fill(11, 2));
    assert_eq!(s[2].data, fill(12, 3));
    assert!(s.iter().all(|x| x.track_id == 1 && x.duration == 3000 && x.description_index == 1));

    // No tfdt: the next fragment continues where the last one ended.
    let frag2 = simple_fragment(2, 1, None, &[(1500, 1, 0, 0)], 20);
    let s = push_all(&mut d, &frag2);
    assert_eq!(s[0].dts, 18000);
    d.end_of_stream().unwrap();
}

#[test]
fn trun_and_tfhd_flag_combinations() {
    // Every combination of the six trun flags, tfhd defaults present or not
    // (falling back to trex), and both trun versions.
    const SYNC: u32 = 0;
    const NON_SYNC: u32 = 0x0001_0000;
    let per_sample: [RunSample; 3] = [(10, 5, SYNC, 2), (20, 3, NON_SYNC, 7), (30, 7, NON_SYNC, 0)];
    let first_flags = 0x0200_0000; // sync, "does not depend on others"
    let mut cases = 0;
    for trun_flags_bits in 0u32..64 {
        let tf = [0x1, 0x4, 0x100, 0x200, 0x400, 0x800]
            .iter()
            .enumerate()
            .filter(|(i, _)| trun_flags_bits & (1 << i) != 0)
            .fold(0, |a, (_, f)| a | f);
        for tfhd_defaults in [false, true] {
            for version in [0u8, 1] {
                cases += 1;
                let init = init_segment();
                // Defaults: tfhd (dur 7, size 4, flags non-sync) or trex for
                // track 1 (dur 3000, size 6, flags 0 = sync).
                let (def_dur, def_size, def_flags) =
                    if tfhd_defaults { (7, 4, NON_SYNC) } else { (3000, 6, SYNC) };
                let expect: Vec<(u32, u32, bool, i64)> = per_sample
                    .iter()
                    .enumerate()
                    .map(|(i, &(d, s, f, c))| {
                        let dur = if tf & 0x100 != 0 { d } else { def_dur };
                        let size = if tf & 0x200 != 0 { s } else { def_size };
                        let flags = if tf & 0x400 != 0 {
                            f
                        } else if i == 0 && tf & 0x4 != 0 {
                            first_flags
                        } else {
                            def_flags
                        };
                        let cto = if tf & 0x800 != 0 { c as i64 } else { 0 };
                        (dur, size, flags & NON_SYNC == 0, cto)
                    })
                    .collect();
                // mdat payload starts right after moof; when the trun has no
                // data offset, tfhd carries an absolute base-data-offset.
                let build = |off: u64| {
                    let mut tfhd_flags = if tf & 0x1 != 0 { 0x02_0000 } else { 0x1 };
                    let mut p = u32b(1).to_vec();
                    if tf & 0x1 == 0 {
                        p.extend_from_slice(&u64b(off));
                    }
                    if tfhd_defaults {
                        tfhd_flags |= 0x8 | 0x10 | 0x20;
                        p.extend_from_slice(&cat(&[&u32b(7), &u32b(4), &u32b(NON_SYNC)]));
                    }
                    let traf = cat(&[
                        &full(b"tfhd", 0, tfhd_flags, &p),
                        &tfdt(100),
                        &trun(version, tf, (off - init.len() as u64) as i32, first_flags, &per_sample),
                    ]);
                    moof(7, &[bx(b"traf", &traf)])
                };
                let moof_len = build(0x1_0000).len() as u64;
                let data_start = init.len() as u64 + moof_len + 8;
                let m = build(data_start);
                let mut payload = Vec::new();
                for (i, e) in expect.iter().enumerate() {
                    payload.extend(fill(i as u8 + 1, e.1));
                }
                let stream = cat(&[&init, &m, &bx(b"mdat", &payload)]);
                let (_, samples) = Demuxer::parse_all(&stream)
                    .unwrap_or_else(|e| panic!("flags {tf:#x} defaults {tfhd_defaults} v{version}: {e}"));
                assert_eq!(samples.len(), 3, "flags {tf:#x}");
                let mut dts = 100u64;
                for (i, (s, e)) in samples.iter().zip(&expect).enumerate() {
                    let ctx = format!("flags {tf:#x} defaults {tfhd_defaults} v{version} sample {i}");
                    assert_eq!(s.duration, e.0, "{ctx}");
                    assert_eq!(s.data, fill(i as u8 + 1, e.1), "{ctx}");
                    assert_eq!(s.keyframe, e.2, "{ctx}");
                    assert_eq!(s.dts, dts, "{ctx}");
                    assert_eq!(s.pts, dts as i64 + e.3, "{ctx}");
                    dts += e.0 as u64;
                }
            }
        }
    }
    assert_eq!(cases, 256);
}

#[test]
fn two_trafs_implicit_base_and_multiple_truns() {
    // traf 1 (no base flags) uses the moof start as base and a data offset;
    // traf 2 (no base flags, no data offset) continues after traf 1's data.
    // traf 1 has two truns, the second without a data offset.
    let mut d = Demuxer::new();
    let init = init_segment();
    push_all(&mut d, &init);
    let build = |off: i32| {
        let t1 = cat(&[
            &full(b"tfhd", 0, 0, &u32b(1)),
            &tfdt(0),
            &trun(0, 0x1 | 0x200, off, 0, &[(0, 2, 0, 0), (0, 3, 0, 0)]),
            &trun(0, 0x200, 0, 0, &[(0, 1, 0, 0)]),
        ]);
        let t2 = cat(&[&full(b"tfhd", 0, 0, &u32b(2)), &tfdt(480), &trun(0, 0x200, 0, 0, &[(0, 4, 0, 0)])]);
        moof(3, &[bx(b"traf", &t1), bx(b"traf", &t2)])
    };
    let len = build(0).len() as i32;
    let m = build(len + 8);
    let mdat = bx(b"mdat", &cat(&[&fill(1, 2), &fill(2, 3), &fill(3, 1), &fill(4, 4)]));
    let s = push_all(&mut d, &cat(&[&m, &mdat]));
    assert_eq!(s.len(), 4);
    assert_eq!(s.iter().map(|x| x.track_id).collect::<Vec<_>>(), [1, 1, 1, 2]);
    assert_eq!(s[1].data, fill(2, 3));
    assert_eq!(s[2].data, fill(3, 1));
    // trex durations: 3000 for video, 960 for audio.
    assert_eq!(s.iter().map(|x| x.dts).collect::<Vec<_>>(), [0, 3000, 6000, 480]);
    assert_eq!(s[3].data, fill(4, 4));
}

#[test]
fn byte_at_a_time_matches_whole() {
    let mut stream = init_segment();
    stream.extend(simple_fragment(1, 1, Some(0), &[(3000, 4, 0, 0), (3000, 5, 0x10000, 0)], 1));
    stream.extend(simple_fragment(2, 2, Some(0), &[(960, 3, 0, 0)], 9));
    stream.extend(simple_fragment(3, 1, None, &[(3000, 2, 0, 0)], 30));
    let (_, whole) = Demuxer::parse_all(&stream).unwrap();
    assert_eq!(whole.len(), 4);
    let mut d = Demuxer::new();
    let mut got = Vec::new();
    for b in &stream {
        d.push(std::slice::from_ref(b)).unwrap();
        got.extend(d.take_samples());
    }
    d.end_of_stream().unwrap();
    assert_eq!(got, whole);
    // Buffered bytes are released as the stream is consumed.
    assert!(d.avail().is_empty());
}

#[test]
fn segments_appended_separately_and_styp_sidx_skipped() {
    let mut d = Demuxer::new();
    push_all(&mut d, &init_segment());
    let mut seg = bx(b"styp", &cat(&[b"msdh", &u32b(0), b"msdh"]));
    seg.extend(full(b"sidx", 1, 0, &[0u8; 40]));
    let frag = simple_fragment(1, 2, Some(960), &[(960, 2, 0, 0)], 5);
    // The moof's data offset is relative to the moof, so the prefix is fine.
    seg.extend(frag);
    let s = push_all(&mut d, &seg);
    assert_eq!(s.len(), 1);
    assert_eq!((s[0].track_id, s[0].dts, s[0].data.clone()), (2, 960, fill(5, 2)));
}

#[test]
fn largesize_and_open_ended_mdat() {
    let mut d = Demuxer::new();
    let init = init_segment();
    push_all(&mut d, &init);
    // mdat with size == 1 and a 64-bit largesize: payload starts 16 bytes in.
    let build = |off: i32| {
        let traf = cat(&[
            &full(b"tfhd", 0, 0x02_0000, &u32b(1)),
            &trun(0, 0x1 | 0x200, off, 0, &[(0, 3, 0, 0)]),
        ]);
        moof(1, &[bx(b"traf", &traf)])
    };
    let len = build(0).len() as i32;
    let m = build(len + 16);
    let mut mdat = u32b(1).to_vec();
    mdat.extend_from_slice(b"mdat");
    mdat.extend_from_slice(&u64b(16 + 3));
    mdat.extend(fill(7, 3));
    let s = push_all(&mut d, &cat(&[&m, &mdat]));
    assert_eq!(s[0].data, fill(7, 3));

    // mdat with size 0 runs to the end of the stream.
    let m = build(len + 8);
    let mut mdat = u32b(0).to_vec();
    mdat.extend_from_slice(b"mdat");
    mdat.extend(fill(8, 3));
    d.push(&cat(&[&m, &mdat])).unwrap();
    assert_eq!(d.next_sample().unwrap().data, fill(8, 3));
    d.end_of_stream().unwrap();
}

#[test]
fn reinit_keeps_timeline_and_reset_parser() {
    let mut d = Demuxer::new();
    push_all(&mut d, &init_segment());
    push_all(&mut d, &simple_fragment(1, 1, Some(0), &[(3000, 1, 0, 0)], 1));
    // A partial segment, then abort().
    let half = simple_fragment(2, 1, None, &[(3000, 1, 0, 0)], 2);
    d.push(&half[..10]).unwrap();
    d.reset_parser();
    // New init segment, then a fragment without tfdt continues at 3000.
    push_all(&mut d, &init_segment());
    let s = push_all(&mut d, &simple_fragment(3, 1, None, &[(3000, 1, 0, 0)], 3));
    assert_eq!(s[0].dts, 3000);
}

// ---- plain files ----------------------------------------------------------

/// A plain file: video track 1 with 5 samples in chunks of 2, 2, 1 and audio
/// track 2 with 4 constant-size samples in chunks of 2, interleaved
/// v a v a v in `mdat`. `wide` selects co64/stz2 instead of stco/stsz.
struct Plain {
    bytes: Vec<u8>,
}

const V_SIZES: [u32; 5] = [10, 4, 4, 9, 3];
const A_SIZE: u32 = 6;

fn plain_moov(chunk_base: u64, wide: bool) -> Vec<u8> {
    let v = |i: usize| V_SIZES[i] as u64;
    let a = A_SIZE as u64;
    let vc1 = chunk_base;
    let ac1 = vc1 + v(0) + v(1);
    let vc2 = ac1 + 2 * a;
    let ac2 = vc2 + v(2) + v(3);
    let vc3 = ac2 + 2 * a;
    let offsets = |chunks: &[u64]| {
        if wide {
            let mut p = u32b(chunks.len() as u32).to_vec();
            for c in chunks {
                p.extend_from_slice(&u64b(*c));
            }
            full(b"co64", 0, 0, &p)
        } else {
            let rows: Vec<[u32; 1]> = chunks.iter().map(|c| [*c as u32]).collect();
            let rows: Vec<&[u32]> = rows.iter().map(|r| &r[..]).collect();
            full(b"stco", 0, 0, &table(&rows))
        }
    };
    let v_sizes = if wide {
        let mut p = vec![0, 0, 0, 8];
        p.extend_from_slice(&u32b(5));
        p.extend(V_SIZES.iter().map(|&s| s as u8));
        full(b"stz2", 0, 0, &p)
    } else {
        full(b"stsz", 0, 0, &cat(&[&u32b(0), &u32b(5), &table(&[&V_SIZES])[4..]]))
    };
    let video = cat(&[
        &stsd(&[video_entry(b"vp09", 64, 48, &full(b"vpcC", 1, 0, &[0; 8]))]),
        &full(b"stts", 0, 0, &table(&[&[5, 100]])),
        &full(b"ctts", 0, 0, &table(&[&[1, 200], &[2, 0], &[2, 100]])),
        &v_sizes,
        &full(b"stsc", 0, 0, &table(&[&[1, 2, 1], &[3, 1, 1]])),
        &offsets(&[vc1, vc2, vc3]),
        &full(b"stss", 0, 0, &table(&[&[1], &[4]])),
    ]);
    let audio = cat(&[
        &stsd(&[audio_entry(b"Opus", 2, 48_000, &bx(b"dOps", DOPS))]),
        &full(b"stts", 0, 0, &table(&[&[2, 960], &[2, 480]])),
        &full(b"stsz", 0, 0, &cat(&[&u32b(A_SIZE), &u32b(4)])),
        &full(b"stsc", 0, 0, &table(&[&[1, 2, 1]])),
        &offsets(&[ac1, ac2]),
    ]);
    bx(
        b"moov",
        &cat(&[
            &mvhd(1000, 500),
            &trak(1, b"vide", 1000, (64, 48), &video),
            &trak(2, b"soun", 48_000, (0, 0), &audio),
        ]),
    )
}

fn plain_mdat_payload() -> Vec<u8> {
    let v = |i: usize| fill(0x10 + i as u8, V_SIZES[i]);
    let a = |i: usize| fill(0x20 + i as u8, A_SIZE);
    cat(&[&v(0), &v(1), &a(0), &a(1), &v(2), &v(3), &a(2), &a(3), &v(4)])
}

fn plain_file(moov_first: bool, wide: bool) -> Plain {
    let ftyp = ftyp();
    let payload = plain_mdat_payload();
    let bytes = if moov_first {
        let moov_len = plain_moov(0, wide).len() as u64;
        let base = ftyp.len() as u64 + moov_len + 8;
        cat(&[&ftyp, &plain_moov(base, wide), &bx(b"mdat", &payload)])
    } else {
        let base = ftyp.len() as u64 + 8;
        cat(&[&ftyp, &bx(b"mdat", &payload), &plain_moov(base, wide)])
    };
    Plain { bytes }
}

fn check_plain(samples: &[Sample]) {
    // Stream (offset) order: v0 v1 a0 a1 v2 v3 a2 a3 v4.
    let order: Vec<(u32, u8)> = samples.iter().map(|s| (s.track_id, s.data[0])).collect();
    assert_eq!(
        order,
        [(1, 0x10), (1, 0x11), (2, 0x20), (2, 0x21), (1, 0x12), (1, 0x13), (2, 0x22), (2, 0x23), (1, 0x14)]
    );
    let video: Vec<&Sample> = samples.iter().filter(|s| s.track_id == 1).collect();
    assert_eq!(video.iter().map(|s| s.dts).collect::<Vec<_>>(), [0, 100, 200, 300, 400]);
    assert_eq!(video.iter().map(|s| s.pts).collect::<Vec<_>>(), [200, 100, 200, 400, 500]);
    assert_eq!(video.iter().map(|s| s.keyframe).collect::<Vec<_>>(), [true, false, false, true, false]);
    for (i, s) in video.iter().enumerate() {
        assert_eq!(s.data, fill(0x10 + i as u8, V_SIZES[i]));
        assert_eq!(s.duration, 100);
    }
    let audio: Vec<&Sample> = samples.iter().filter(|s| s.track_id == 2).collect();
    assert_eq!(audio.iter().map(|s| s.dts).collect::<Vec<_>>(), [0, 960, 1920, 2400]);
    assert_eq!(audio.iter().map(|s| s.duration).collect::<Vec<_>>(), [960, 960, 480, 480]);
    assert!(audio.iter().all(|s| s.keyframe && s.data.len() == A_SIZE as usize));
}

#[test]
fn plain_file_moov_first() {
    let (tracks, samples) = Demuxer::parse_all(&plain_file(true, false).bytes).unwrap();
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0].codec(), Codec::Vp9);
    check_plain(&samples);
}

#[test]
fn plain_file_moov_last() {
    let (_, samples) = Demuxer::parse_all(&plain_file(false, false).bytes).unwrap();
    check_plain(&samples);
}

#[test]
fn plain_file_co64_stz2() {
    let (_, samples) = Demuxer::parse_all(&plain_file(true, true).bytes).unwrap();
    check_plain(&samples);
    let (_, samples) = Demuxer::parse_all(&plain_file(false, true).bytes).unwrap();
    check_plain(&samples);
}

#[test]
fn plain_file_streams_samples_before_mdat_ends() {
    let bytes = plain_file(true, false).bytes;
    let mut d = Demuxer::new();
    // Everything except the last 3 bytes (the last video sample's tail).
    d.push(&bytes[..bytes.len() - 2]).unwrap();
    assert_eq!(d.take_samples().len(), 8);
    d.push(&bytes[bytes.len() - 2..]).unwrap();
    assert_eq!(d.take_samples().len(), 1);
    d.end_of_stream().unwrap();
}

#[test]
fn plain_file_in_small_pieces() {
    for moov_first in [true, false] {
        let bytes = plain_file(moov_first, false).bytes;
        for step in [1, 3, 7, 64] {
            let mut d = Demuxer::new();
            let mut got = Vec::new();
            for piece in bytes.chunks(step) {
                d.push(piece).unwrap();
                got.extend(d.take_samples());
            }
            d.end_of_stream().unwrap();
            check_plain(&got);
        }
    }
}

// ---- malformed input --------------------------------------------------------

#[test]
fn errors() {
    // Box size smaller than its header.
    let mut d = Demuxer::new();
    assert_eq!(d.push(&[0, 0, 0, 4, b'f', b'r', b'e', b'e']), Err(Error::Invalid("box size smaller than its header")));

    // moof before moov.
    let mut d = Demuxer::new();
    let frag = simple_fragment(1, 1, Some(0), &[(1, 1, 0, 0)], 1);
    assert_eq!(d.push(&frag), Err(Error::Invalid("moof before moov")));

    // A traf for a track the init segment does not have.
    let mut d = Demuxer::new();
    d.push(&init_segment()).unwrap();
    let frag = simple_fragment(1, 9, Some(0), &[(1, 1, 0, 0)], 1);
    assert_eq!(d.push(&frag), Err(Error::Invalid("traf for a track not in moov")));

    // A sample that runs past the end of its mdat.
    let mut d = Demuxer::new();
    d.push(&init_segment()).unwrap();
    let mut frag = simple_fragment(1, 1, Some(0), &[(1, 4, 0, 0)], 1);
    // Shrink the mdat: drop a payload byte and fix its size field.
    frag.pop();
    let mdat_at = frag.len() - 3 - 8;
    frag[mdat_at..mdat_at + 4].copy_from_slice(&u32b(8 + 3));
    assert_eq!(d.push(&frag), Err(Error::Invalid("sample data runs past the end of mdat")));

    // Stream ending inside a box.
    let mut d = Demuxer::new();
    let init = init_segment();
    d.push(&init[..init.len() - 1]).unwrap();
    assert_eq!(d.end_of_stream(), Err(Error::Truncated("top-level box")));

    // Truncated trun table.
    let mut d = Demuxer::new();
    d.push(&init_segment()).unwrap();
    let traf = cat(&[&full(b"tfhd", 0, 0x02_0000, &u32b(1)), &full(b"trun", 0, 0x200, &cat(&[&u32b(1000), &u32b(1)]))]);
    assert_eq!(d.push(&moof(1, &[bx(b"traf", &traf)])), Err(Error::Truncated("trun")));

    // stsz says more samples than the chunks hold.
    let stbl = cat(&[
        &stsd(&[audio_entry(b"Opus", 2, 48_000, &[])]),
        &full(b"stsz", 0, 0, &cat(&[&u32b(4), &u32b(1_000_000)])),
        &full(b"stsc", 0, 0, &table(&[&[1, 1, 1]])),
        &full(b"stco", 0, 0, &table(&[&[0]])),
    ]);
    let moov = bx(b"moov", &cat(&[&mvhd(1000, 0), &trak(1, b"soun", 48_000, (0, 0), &stbl)]));
    assert_eq!(Demuxer::parse_all(&moov).unwrap_err(), Error::Invalid("chunks hold fewer samples than stsz lists"));
}

/// Deterministic mutation fuzzing: flipped bytes and truncations of valid
/// streams must give errors, never panics.
#[test]
fn mutations_do_not_panic() {
    let mut fragmented = init_segment();
    fragmented.extend(simple_fragment(1, 1, Some(0), &[(3000, 4, 0, 5), (3000, 5, 0x10000, -5)], 1));
    fragmented.extend(simple_fragment(2, 2, None, &[(960, 3, 0, 0)], 9));
    let inputs = [fragmented, plain_file(true, false).bytes, plain_file(false, true).bytes];
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut rand = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for input in &inputs {
        for _ in 0..1500 {
            let mut data = input.clone();
            for _ in 0..1 + rand() % 4 {
                let i = (rand() % data.len() as u64) as usize;
                data[i] = match rand() % 4 {
                    0 => 0,
                    1 => 0xff,
                    2 => data[i].wrapping_add(1),
                    _ => rand() as u8,
                };
            }
            if rand() % 4 == 0 {
                data.truncate((rand() % data.len() as u64) as usize);
            }
            let step = 1 + (rand() % 50) as usize;
            let mut d = Demuxer::new();
            let mut ok = true;
            for piece in data.chunks(step) {
                if d.push(piece).is_err() {
                    ok = false;
                    break;
                }
            }
            if ok {
                let _ = d.end_of_stream();
            }
            let _ = d.take_samples();
        }
    }
}

// ---- hostile sizes --------------------------------------------------------

/// A track of `count` samples of 4 bytes from a few bytes of tables: one
/// chunk holding them all.
fn many_sample_trak(id: u32, count: u32) -> Vec<u8> {
    let stbl = cat(&[
        &stsd(&[audio_entry(b"Opus", 2, 48_000, &[])]),
        &full(b"stts", 0, 0, &table(&[&[count, 960]])),
        &full(b"stsz", 0, 0, &cat(&[&u32b(4), &u32b(count)])),
        &full(b"stsc", 0, 0, &table(&[&[1, u32::MAX, 1]])),
        &full(b"stco", 0, 0, &table(&[&[0]])),
    ]);
    trak(id, b"soun", 48_000, (0, 0), &stbl)
}

#[test]
fn moov_sample_budget_covers_all_tracks() {
    // Each track is under the per-track cap; together they are not.
    let traks: Vec<Vec<u8>> = (1..=3).map(|id| many_sample_trak(id, 1_500_000)).collect();
    let moov = bx(b"moov", &cat(&[&mvhd(1000, 0), &traks[0], &traks[1], &traks[2]]));
    let mut d = Demuxer::new();
    assert_eq!(d.push(&moov), Err(Error::Unsupported("too many samples in moov")));
    // A normal sample count is still fine.
    let moov = bx(b"moov", &cat(&[&mvhd(1000, 0), &many_sample_trak(1, 1000)]));
    let mut d = Demuxer::new();
    d.push(&moov).unwrap();
    assert_eq!(d.tracks().len(), 1);
}

#[test]
fn moov_track_count_is_bounded() {
    let empty = |id| trak(id, b"soun", 48_000, (0, 0), &cat(&[&stsd(&[]), &empty_tables()]));
    let many: Vec<u8> = (1..=257).flat_map(empty).collect();
    let moov = bx(b"moov", &cat(&[&mvhd(1000, 0), &many]));
    assert_eq!(Demuxer::new().push(&moov), Err(Error::Unsupported("too many tracks")));
    let few: Vec<u8> = (1..=4).flat_map(empty).collect();
    let moov = bx(b"moov", &cat(&[&mvhd(1000, 0), &few]));
    let mut d = Demuxer::new();
    d.push(&moov).unwrap();
    assert_eq!(d.tracks().len(), 4);
}

#[test]
fn moofs_without_mdat_cannot_queue_samples_without_limit() {
    // Field-less truns of 2^18 samples (trex size 6), about 50 bytes each,
    // and no mdat ever: the pending queue must stop growing.
    let mut d = Demuxer::new();
    d.push(&init_segment()).unwrap();
    let traf = cat(&[&full(b"tfhd", 0, 0x02_0000, &u32b(1)), &full(b"trun", 0, 0, &u32b(1 << 18))]);
    let frag = moof(1, &[bx(b"traf", &traf)]);
    let mut failed = None;
    for i in 0..64 {
        if let Err(e) = d.push(&frag) {
            failed = Some((i, e));
            break;
        }
    }
    assert_eq!(failed, Some((16, Error::Unsupported("too many samples waiting for data"))));
}

#[test]
fn empty_field_less_trun_is_bounded() {
    // tfhd default size 0 and a trun with no per-sample fields: samples
    // without data, as many as the count says.
    let run = |count: u32| {
        let tfhd = full(b"tfhd", 0, 0x02_0010, &cat(&[&u32b(1), &u32b(0)]));
        let traf = cat(&[&tfhd, &full(b"trun", 0, 0, &u32b(count))]);
        moof(1, &[bx(b"traf", &traf)])
    };
    let mut d = Demuxer::new();
    d.push(&init_segment()).unwrap();
    assert_eq!(d.push(&run(100_000)), Err(Error::Invalid("trun of many empty samples")));
    let mut d = Demuxer::new();
    d.push(&init_segment()).unwrap();
    d.push(&run(10)).unwrap();
}
