#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&tag, rest)) = data.split_first() else {
        return;
    };
    match tag % 6 {
        0 => {
            // QUIC frame decoder
            let _ = slop_quic::frame::Frame::decode_all(rest);
        }
        1 => {
            // QUIC coalesced datagram / header splitter
            let _ = slop_quic::packet::split_datagram(rest, 8);
            let _ = slop_quic::packet::split_datagram(rest, 0);
        }
        2 => {
            // HTTP/3 QPACK encoder stream + header block decoder + Huffman
            let _ = slop_quic::qpack::huffman_decode(rest);
            let mut dec = slop_quic::qpack::QpackDecoder::new(4096);
            let mid = rest.len() / 2;
            let _ = dec.process_encoder_stream(&rest[..mid]);
            let _ = dec.decode(&rest[mid..]);
            let _ = dec.decode(rest);
        }
        3 => {
            // QUIC transport parameters decoder
            let _ = slop_quic::transport_params::TransportParams::decode(rest);
        }
        4 => {
            // HTTP/3 frame decoder (walk all frames in stream)
            let mut pos = 0;
            while pos < rest.len() {
                match slop_quic::h3::decode_h3_frame(&rest[pos..]) {
                    Ok(Some((_, consumed))) if consumed > 0 => pos += consumed,
                    _ => break,
                }
            }
        }
        _ => {
            // QUIC varint + QPACK integer decoder
            let _ = slop_quic::varint::decode_varint(rest);
            for prefix in 1..=8 {
                let mut pos = 0;
                let _ = slop_quic::qpack::decode_int(rest, &mut pos, prefix);
            }
        }
    }
});
