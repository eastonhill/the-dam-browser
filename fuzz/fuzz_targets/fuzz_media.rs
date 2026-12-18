#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&tag, rest)) = data.split_first() else {
        return;
    };
    match tag % 8 {
        0 => {
            // MP4 one-shot + chunked demux + decode first few VP8/VP9/Opus samples
            if let Ok((tracks, samples)) = slop_media::mp4::Demuxer::parse_all(rest) {
                let mut vp8 = slop_media::vp8::Decoder::new();
                let mut vp9 = slop_media::vp9::Decoder::new();
                let mut opus = slop_media::opus::Decoder::new(2).ok();
                for s in samples.iter().take(4) {
                    if let Some(t) = tracks.iter().find(|t| t.id == s.track_id) {
                        match t.codec() {
                            slop_media::mp4::Codec::Vp8 => {
                                let _ = vp8.decode(&s.data);
                            }
                            slop_media::mp4::Codec::Vp9 => {
                                let _ = vp9.decode(&s.data);
                            }
                            slop_media::mp4::Codec::Opus => {
                                if let Some(d) = opus.as_mut() {
                                    let _ = d.decode_float(&s.data);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            let mut d = slop_media::mp4::Demuxer::new();
            let mid = rest.len() / 2;
            if d.push(&rest[..mid]).is_ok() {
                let _ = d.push(&rest[mid..]);
                let _ = d.end_of_stream();
            }
        }
        1 => {
            // WebM / Matroska one-shot + chunked demux + decode first few VP8/VP9/Opus frames
            if let Ok(file) = slop_media::webm::parse(rest) {
                let mut vp8 = slop_media::vp8::Decoder::new();
                let mut vp9 = slop_media::vp9::Decoder::new();
                let mut opus = slop_media::opus::Decoder::new(2).ok();
                for f in file.frames.iter().take(4) {
                    if let Some(t) = file.tracks.iter().find(|t| t.number == f.track) {
                        match t.codec_id.as_str() {
                            "V_VP8" => {
                                let _ = vp8.decode(&f.data);
                            }
                            "V_VP9" => {
                                let _ = vp9.decode(&f.data);
                            }
                            "A_OPUS" => {
                                if let Some(d) = opus.as_mut() {
                                    let _ = d.decode_float(&f.data);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            let mut d = slop_media::webm::Demuxer::new();
            let mid = rest.len() / 2;
            if d.push(&rest[..mid]).is_ok() {
                let _ = d.push(&rest[mid..]);
                let _ = d.finish();
            }
        }
        2 => {
            // Ogg container + chained Vorbis/Opus init + decode first packets
            let packets = slop_media::ogg::read_packets(rest);
            if packets.len() >= 3 {
                if let Ok(mut dec) = slop_media::vorbis::Decoder::new(
                    &packets[0].data,
                    &packets[1].data,
                    &packets[2].data,
                ) {
                    for p in packets.iter().skip(3).take(4) {
                        let _ = dec.decode(&p.data);
                    }
                }
            }
            if let Some(first) = packets.first() {
                if let Ok(head) = slop_media::opus::OpusHead::parse(&first.data) {
                    if let Ok(mut dec) = slop_media::opus::StreamDecoder::new(&head) {
                        for p in packets.iter().skip(2).take(4) {
                            let _ = dec.decode(&p.data);
                        }
                    }
                }
            }
        }
        3 => {
            // VP8 video frame decoder
            let mut dec = slop_media::vp8::Decoder::new();
            let _ = dec.decode(rest);
        }
        4 => {
            // VP9 superframe splitter + decoder
            let _ = slop_media::vp9::split_superframe(rest);
            let mut dec = slop_media::vp9::Decoder::new();
            let _ = dec.decode(rest);
        }
        5 => {
            // Opus packet parser + stereo decoder + OpusHead
            let _ = slop_media::opus::parse_packet(rest);
            let _ = slop_media::opus::OpusHead::parse(rest);
            if let Ok(mut dec) = slop_media::opus::Decoder::new(2) {
                let _ = dec.decode_float(rest);
            }
        }
        6 => {
            // Vorbis header parsers + 3-slice setup decode
            let _ = slop_media::vorbis::Identification::parse(rest);
            let _ = slop_media::vorbis::Comments::parse(rest);
            if rest.len() >= 6 {
                let a = rest[0] as usize % rest.len();
                let b = a + (rest[1] as usize % (rest.len() - a).max(1));
                let body = &rest[2..];
                let a = a.min(body.len());
                let b = b.min(body.len());
                let (p0, tail) = body.split_at(a);
                let (p1, p2) = tail.split_at(b.saturating_sub(a).min(tail.len()));
                let _ = slop_media::vorbis::Decoder::new(p0, p1, p2);
            }
        }
        _ => {
            // AAC AudioSpecificConfig / esds parser
            let _ = slop_media::codec::AacConfig::parse(rest);
            let _ = slop_media::codec::AacConfig::strip_same_rate_sbr(rest);
            let _ = slop_media::codec::audio_specific_config(rest);
        }
    }
});
