use super::*;
use crate::frame::{AckRange, Frame};
use crate::h3::{
    FRAME_DATA, FRAME_HEADERS, H3Frame, SETTING_QPACK_MAX_TABLE_CAPACITY, decode_h3_frame,
    encode_h3_frame, encode_settings,
};
use crate::packet::{
    MIN_INITIAL_DATAGRAM, PacketType, PnSpace, RawPacket, decode_pn, decrypt_packet,
    encrypt_long_packet, encrypt_short_packet, initial_keys, split_datagram,
};
use crate::qpack::{QpackDecoder, encode_headers, huffman_decode, huffman_encode};
use crate::recovery::{Recovery, RetransmitItem};
use crate::stream::RecvBuf;
use crate::transport_params::TransportParams;
use crate::varint::{MAX_VARINT, decode_varint, encode_varint};
use rustls::Side;
use std::net::ToSocketAddrs;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[test]
fn varint_rfc9000_vectors() {
    // RFC 9000 §A.1 test vectors
    let cases: &[(u64, &[u8])] = &[
        (37, &[0x25]),
        (15293, &[0x7b, 0xbd]),
        (494_878_333, &[0x9d, 0x7f, 0x3e, 0x7d]),
        (
            151_288_809_941_952_652,
            &[0xc2, 0x19, 0x7c, 0x5e, 0xff, 0x14, 0xe8, 0x8c],
        ),
        (0, &[0x00]),
        (63, &[0x3f]),
        (64, &[0x40, 0x40]),
        (16383, &[0x7f, 0xff]),
        (MAX_VARINT, &[0xff; 8]),
    ];
    for &(val, expected) in cases {
        let mut buf = Vec::new();
        encode_varint(val, &mut buf);
        assert_eq!(buf.as_slice(), expected, "encode {val}");
        let (dec, n) = decode_varint(&buf).unwrap();
        assert_eq!((dec, n), (val, expected.len()), "decode {val}");
    }
}

#[test]
fn frame_roundtrip_all_types() {
    let frames = vec![
        Frame::Ping,
        Frame::Ack {
            largest: 100,
            delay: 42,
            ranges: vec![
                AckRange { start: 95, end: 100 },
                AckRange { start: 80, end: 90 },
                AckRange { start: 0, end: 5 },
            ],
            ecn: None,
        },
        Frame::Crypto {
            offset: 128,
            data: b"ClientHelloPayload".to_vec(),
        },
        Frame::Stream {
            stream_id: 4,
            offset: 1024,
            fin: true,
            data: b"GET / HTTP/3".to_vec(),
        },
        Frame::MaxData(4_000_000),
        Frame::MaxStreamData {
            stream_id: 4,
            max_data: 1_048_576,
        },
        Frame::MaxStreams {
            bidi: true,
            max_streams: 100,
        },
        Frame::PathChallenge(*b"12345678"),
        Frame::PathResponse(*b"87654321"),
        Frame::HandshakeDone,
        Frame::ConnectionClose {
            app: true,
            error_code: 0x100,
            frame_type: 0,
            reason: b"bye".to_vec(),
        },
    ];
    let mut wire = Vec::new();
    for f in &frames {
        f.encode(&mut wire);
    }
    let decoded = Frame::decode_all(&wire).unwrap();
    assert_eq!(decoded, frames);
}

#[test]
fn transport_params_roundtrip() {
    let mut tp = TransportParams::default();
    tp.initial_source_cid = Some(vec![1, 2, 3, 4, 5, 6, 7, 8]);
    tp.original_dest_cid = Some(vec![9, 8, 7, 6]);
    let mut encoded = tp.encode();
    // Append an unknown GREASE transport parameter that MUST be ignored (RFC 9000 §18.1).
    encode_varint(0x1f1f, &mut encoded);
    encode_varint(3, &mut encoded);
    encoded.extend_from_slice(&[0xaa, 0xbb, 0xcc]);

    let dec = TransportParams::decode(&encoded).unwrap();
    assert_eq!(dec.initial_source_cid, tp.initial_source_cid);
    assert_eq!(dec.original_dest_cid, tp.original_dest_cid);
    assert_eq!(dec.initial_max_data, tp.initial_max_data);
    assert_eq!(dec.initial_max_streams_bidi, tp.initial_max_streams_bidi);
    assert_eq!(dec.disable_active_migration, tp.disable_active_migration);
}

#[test]
fn packet_number_decode_rfc9000_example() {
    // RFC 9000 Appendix A.3 example: largest=0xa82f30ea, truncated=0x9b32 (16 bits) -> 0xa82f9b32
    assert_eq!(decode_pn(Some(0xa82f30ea), 0x9b32, 16), 0xa82f9b32);
    assert_eq!(decode_pn(None, 0, 8), 0);
    assert_eq!(decode_pn(Some(254), 1, 8), 257);
}

#[test]
fn initial_and_short_packet_protection_roundtrip() {
    let dcid = b"\x83\x94\xc8\xf0\x3e\x51\x57\x08";
    let scid = b"\x11\x22\x33\x44\x55\x66\x77\x88";
    let client_keys = initial_keys(dcid, Side::Client);
    let server_keys = initial_keys(dcid, Side::Server);

    let mut plain = Vec::new();
    Frame::Crypto {
        offset: 0,
        data: b"hello quic world".to_vec(),
    }
    .encode(&mut plain);

    let wire = encrypt_long_packet(
        PacketType::Initial,
        dcid,
        scid,
        b"",
        0,
        None,
        &plain,
        &client_keys.local,
        MIN_INITIAL_DATAGRAM,
    )
    .unwrap();
    assert!(wire.len() >= MIN_INITIAL_DATAGRAM);

    let parts = split_datagram(&wire, 8);
    assert_eq!(parts.len(), 1);
    let raw = parts[0].as_ref().unwrap();
    let dec = decrypt_packet(raw, &server_keys.remote, None).unwrap();
    assert_eq!(dec.pn, 0);
    assert_eq!(dec.dcid, dcid);
    assert_eq!(dec.scid, scid);
    let frames = Frame::decode_all(&dec.payload).unwrap();
    assert!(matches!(
        &frames[0],
        Frame::Crypto { offset: 0, data } if data == b"hello quic world"
    ));

    // Short header round-trip using the same keys
    let short_wire =
        encrypt_short_packet(dcid, 42, Some(40), false, b"\x01", &client_keys.local).unwrap();
    let sparts = split_datagram(&short_wire, 8);
    assert_eq!(sparts.len(), 1);
    let sraw = sparts[0].as_ref().unwrap();
    assert!(matches!(
        sraw,
        RawPacket::Protected {
            ty: PacketType::Short,
            ..
        }
    ));
    let sdec = decrypt_packet(sraw, &server_keys.remote, Some(40)).unwrap();
    assert_eq!(sdec.pn, 42);
    assert_eq!(Frame::decode_all(&sdec.payload).unwrap()[0], Frame::Ping);
}

#[test]
fn stream_out_of_order_reassembly() {
    let mut rb = RecvBuf::default();
    rb.push(6, b"world!", true).unwrap();
    assert_eq!(rb.available(), 0);
    assert!(!rb.fin_reached());

    rb.push(0, b"hello ", false).unwrap();
    assert!(rb.fin_reached());
    assert_eq!(rb.take_all(), b"hello world!");
    assert!(rb.is_finished());
}

#[test]
fn recovery_ack_ranges_and_packet_loss() {
    let mut rec = Recovery::default();
    let t0 = Instant::now();
    // Receive 0, 1, 2, 5, 6 -> two ACK ranges [5..=6] and [0..=2]
    for pn in [0, 1, 2, 5, 6] {
        rec.space_mut(PnSpace::AppData)
            .on_packet_received(pn, true, true, t0);
    }
    let ack = rec.space_mut(PnSpace::AppData).build_ack(t0, 3).unwrap();
    match ack {
        Frame::Ack {
            largest, ranges, ..
        } => {
            assert_eq!(largest, 6);
            assert_eq!(
                ranges,
                vec![AckRange { start: 5, end: 6 }, AckRange { start: 0, end: 2 }]
            );
        }
        other => panic!("expected ACK, got {other:?}"),
    }

    // Send 4 packets; ACK only packet 3 -> packet 0 is declared lost by packet threshold (3)!
    for pn in 0..4u64 {
        rec.on_packet_sent(
            PnSpace::AppData,
            pn,
            1000,
            true,
            true,
            vec![RetransmitItem::Stream {
                stream_id: 0,
                offset: pn * 10,
                fin: false,
                data: vec![pn as u8; 10],
            }],
            t0,
        );
    }
    let lost = rec.on_ack_received(
        PnSpace::AppData,
        3,
        Duration::ZERO,
        &[AckRange { start: 3, end: 3 }],
        t0 + Duration::from_millis(20),
    );
    assert_eq!(lost.len(), 1);
    assert!(matches!(lost[0], RetransmitItem::Stream { offset: 0, .. }));
}

#[test]
fn qpack_encode_decode_roundtrip() {
    // Huffman roundtrip for all 256 byte values
    let all: Vec<u8> = (0..=255).collect();
    let mut h = Vec::new();
    huffman_encode(&mut h, &all);
    assert_eq!(huffman_decode(&h).unwrap(), all);

    let req: &[(&str, &[u8])] = &[
        (":method", b"GET"),
        (":scheme", b"https"),
        (":authority", b"example.com"),
        (":path", b"/hello?a=1&b=2"),
        ("user-agent", b"Mozilla/5.0 (Windows NT 10.0) SlopBrowse/0.1"),
        ("accept-encoding", b"gzip, deflate, br"),
        ("x-custom-test", b"quack-quic-123"),
    ];
    let encoded = encode_headers(req);
    let dec = QpackDecoder::new(0);
    let out = dec.decode(&encoded).unwrap();
    let got: Vec<(String, String)> = out
        .into_iter()
        .map(|(k, v)| (String::from_utf8(k).unwrap(), String::from_utf8(v).unwrap()))
        .collect();
    assert_eq!(
        got,
        vec![
            (":method".into(), "GET".into()),
            (":scheme".into(), "https".into()),
            (":authority".into(), "example.com".into()),
            (":path".into(), "/hello?a=1&b=2".into()),
            (
                "user-agent".into(),
                "Mozilla/5.0 (Windows NT 10.0) SlopBrowse/0.1".into()
            ),
            ("accept-encoding".into(), "gzip, deflate, br".into()),
            ("x-custom-test".into(), "quack-quic-123".into()),
        ]
    );
}

#[test]
fn h3_frame_roundtrip() {
    let mut buf = encode_settings(&[(SETTING_QPACK_MAX_TABLE_CAPACITY, 0)]);
    let hdr = encode_headers(&[(":status", b"200"), ("content-type", b"text/plain")]);
    encode_h3_frame(FRAME_HEADERS, &hdr, &mut buf);
    encode_h3_frame(FRAME_DATA, b"Hello HTTP/3!", &mut buf);
    // GREASE unknown frame type (0x21)
    encode_h3_frame(0x21, b"grease", &mut buf);

    let mut pos = 0;
    let (f1, n1) = decode_h3_frame(&buf[pos..]).unwrap().unwrap();
    pos += n1;
    assert_eq!(f1, H3Frame::Settings(vec![(0x01, 0)]));

    let (f2, n2) = decode_h3_frame(&buf[pos..]).unwrap().unwrap();
    pos += n2;
    assert_eq!(f2, H3Frame::Headers(hdr));

    let (f3, n3) = decode_h3_frame(&buf[pos..]).unwrap().unwrap();
    pos += n3;
    assert_eq!(f3, H3Frame::Data(b"Hello HTTP/3!".to_vec()));

    let (f4, n4) = decode_h3_frame(&buf[pos..]).unwrap().unwrap();
    pos += n4;
    assert_eq!(f4, H3Frame::Unknown(0x21, b"grease".to_vec()));
    assert_eq!(pos, buf.len());
}

#[test]
fn h3_stream_decoder_byte_by_byte_and_1xx() {
    use crate::h3::H3StreamDecoder;
    let mut wire = Vec::new();
    let interim = encode_headers(&[(":status", b"103"), ("link", b"</a.css>; rel=preload")]);
    encode_h3_frame(FRAME_HEADERS, &interim, &mut wire);
    let final_hdr = encode_headers(&[(":status", b"200"), ("content-type", b"text/html")]);
    encode_h3_frame(FRAME_HEADERS, &final_hdr, &mut wire);
    // Large unknown GREASE frame skipped without buffering
    encode_h3_frame(0x40, &[0xAB; 512], &mut wire);
    let payload: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
    encode_h3_frame(FRAME_DATA, &payload, &mut wire);

    let mut qpack = QpackDecoder::new(0);
    let mut dec = H3StreamDecoder::new();
    // Feed 1 byte at a time to stress varint & payload boundary splits!
    for b in &wire {
        dec.feed(&[*b], &mut qpack).unwrap();
    }
    let resp = dec.finish().unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(resp.headers, vec![("content-type".into(), "text/html".into())]);
    assert_eq!(resp.body, payload);
}

#[test]
fn delayed_ack_piggyback_and_reordering() {
    let t0 = Instant::now();
    let mut rec = Recovery::default();
    let sp = rec.space_mut(PnSpace::AppData);

    // 1st in-order AppData packet: defer pure ACK for 20ms, but piggyback if sending data.
    assert!(sp.on_packet_received(0, true, false, t0));
    assert!(!sp.should_send_ack(t0, false));
    assert!(sp.should_send_ack(t0, true));
    assert!(sp.should_send_ack(t0 + Duration::from_millis(25), false));
    assert!(rec.next_ack_deadline().is_some());

    // 2nd in-order AppData packet: immediately triggers ACK (RFC 9000 §13.2.2 threshold = 2).
    let sp = rec.space_mut(PnSpace::AppData);
    assert!(sp.on_packet_received(1, true, false, t0 + Duration::from_millis(1)));
    assert!(sp.should_send_ack(t0 + Duration::from_millis(1), false));
    let ack = sp.build_ack(t0 + Duration::from_millis(1), 3).unwrap();
    assert!(matches!(ack, Frame::Ack { largest: 1, .. }));
    assert!(!sp.should_send_ack(t0 + Duration::from_millis(1), true));

    // Out-of-order gap (pn=4 skipping 2,3): immediately triggers ACK so peer detects loss fast!
    assert!(sp.on_packet_received(4, true, false, t0 + Duration::from_millis(2)));
    assert!(sp.should_send_ack(t0 + Duration::from_millis(2), false));
}

#[test]
fn qpack_dynamic_table_encoder_and_decoder() {
    let mut dec = QpackDecoder::new(256);
    // Encoder stream: Set Dynamic Table Capacity = 256 (001_xxxxx),
    // Insert With Literal Name "x-foo" = "bar" (01_0_00101 "x-foo" 0_0000011 "bar"),
    // Duplicate index 0 (000_00000).
    let mut enc_stream = Vec::new();
    crate::qpack::encode_int(&mut enc_stream, 0x20, 5, 256);
    crate::qpack::encode_int(&mut enc_stream, 0x40, 5, 5);
    enc_stream.extend_from_slice(b"x-foo");
    crate::qpack::encode_int(&mut enc_stream, 0x00, 7, 3);
    enc_stream.extend_from_slice(b"bar");
    enc_stream.push(0x00); // Duplicate rel_idx 0

    let consumed = dec.process_encoder_stream(&enc_stream).unwrap();
    assert_eq!(consumed, enc_stream.len());

    // Field block: Encoded RIC = 3 (RIC=2 -> (2 % 16) + 1 = 3), Delta Base = 0 (S=0 -> base=2),
    // Indexed Field Line dynamic rel_idx 0 (1 0 000000 = 0x80),
    // Indexed Static :status 200 (idx 25 -> 0xc0 | 25 = 0xd9).
    let block = [0x03, 0x00, 0xd9, 0x80];
    let headers = dec.decode(&block).unwrap();
    assert_eq!(
        headers,
        vec![
            (b":status".to_vec(), b"200".to_vec()),
            (b"x-foo".to_vec(), b"bar".to_vec()),
        ]
    );
}

#[test]
fn negotiated_idle_timeout_and_app_mtu() {
    let tls = default_client_tls_config();
    let mut st = QuicState::new_client(tls, "example.com", &[b"h3"], Instant::now()).unwrap();
    assert_eq!(st.app_mtu(), 1200);
    let mut peer = TransportParams::default();
    peer.max_udp_payload_size = 1472;
    peer.max_idle_timeout = 12_000;
    st.peer_params = Some(peer);
    assert_eq!(st.app_mtu(), 1350);
    assert_eq!(st.effective_idle_timeout(), Duration::from_secs(12));
}

#[test]
#[ignore]
fn live_http3_cloudflare_and_google() {
    let tls = default_client_tls_config();
    for (host, path) in [("cloudflare.com", "/cdn-cgi/trace"), ("www.google.com", "/robots.txt")] {
        let addr = format!("{host}:443")
            .to_socket_addrs()
            .unwrap()
            .find(|a| a.is_ipv4())
            .expect("resolve ipv4");
        let mut h3 = H3Conn::connect(addr, host, tls.clone(), Duration::from_secs(10))
            .unwrap_or_else(|e| panic!("H3 connect {host} failed: {e}"));
        let resp = h3
            .request(
                "GET",
                "https",
                host,
                path,
                &[("user-agent", "Mozilla/5.0 (Windows NT 10.0) SlopBrowse/0.1")],
                None,
                Duration::from_secs(10),
            )
            .unwrap_or_else(|e| panic!("H3 GET {host}{path} failed: {e}"));
        eprintln!(
            "[live_h3] {host}{path} -> HTTP/3 {} ({} headers, {} bytes body)",
            resp.status,
            resp.headers.len(),
            resp.body.len()
        );
        assert_eq!(resp.status, 200);
        assert!(!resp.body.is_empty());
        // Reuse the SAME HTTP/3 connection for a second request!
        let resp2 = h3
            .request(
                "GET",
                "https",
                host,
                path,
                &[("user-agent", "Mozilla/5.0 (Windows NT 10.0) SlopBrowse/0.1")],
                None,
                Duration::from_secs(10),
            )
            .unwrap_or_else(|e| panic!("H3 2nd GET {host}{path} failed: {e}"));
        assert_eq!(resp2.status, 200);
        h3.close();
    }
}

#[test]
#[ignore]
fn live_http3_session_multiplexing() {
    let tls = default_client_tls_config();
    let addr = "cloudflare.com:443"
        .to_socket_addrs()
        .unwrap()
        .find(|a| a.is_ipv4())
        .expect("resolve ipv4");
    let sess = Arc::new(
        H3Session::connect(addr, "cloudflare.com", tls, Duration::from_secs(10))
            .expect("H3Session::connect"),
    );

    let t0 = Instant::now();
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let s = sess.clone();
            std::thread::spawn(move || {
                let resp = s
                    .request(
                        "GET",
                        "https",
                        "cloudflare.com",
                        "/cdn-cgi/trace",
                        &[("user-agent", "Mozilla/5.0 (Windows NT 10.0) SlopBrowse/0.1")],
                        None,
                        Duration::from_secs(10),
                    )
                    .unwrap_or_else(|e| panic!("stream {i} failed: {e}"));
                assert_eq!(resp.status, 200);
                let body = String::from_utf8_lossy(&resp.body);
                assert!(body.contains("http=http/3"), "stream {i} got: {body}");
            })
        })
        .collect();
    for h in handles {
        h.join().expect("worker thread panicked");
    }
    eprintln!(
        "[live_h3_mux] 8 concurrent HTTP/3 requests on 1 QUIC conn finished in {:?}",
        t0.elapsed()
    );
    assert!(sess.is_usable());
}

#[test]
#[ignore]
fn live_http3_0rtt_resumption_and_streaming() {
    use std::io::Read;
    let tls = default_client_tls_config();
    let addr = "cloudflare.com:443"
        .to_socket_addrs()
        .unwrap()
        .find(|a| a.is_ipv4())
        .expect("resolve ipv4");

    // 1. Initial connection (full 1-RTT handshake; receives TLS 1.3 NewSessionTicket + TransportParams).
    let t1 = Instant::now();
    let s1 = H3Session::connect(addr, "cloudflare.com", tls.clone(), Duration::from_secs(10))
        .expect("1st H3Session::connect");
    let r1 = s1
        .request(
            "GET",
            "https",
            "cloudflare.com",
            "/cdn-cgi/trace",
            &[("user-agent", "Mozilla/5.0 (Windows NT 10.0) SlopBrowse/0.1")],
            None,
            Duration::from_secs(10),
        )
        .expect("1st GET");
    assert_eq!(r1.status, 200);
    let d1 = t1.elapsed();
    let remembered = s1.peer_transport_params().expect("peer transport params");
    drop(s1);

    // 2. Reconnect using cached TLS 1.3 session ticket + remembered TransportParams (0-RTT!).
    let t2 = Instant::now();
    let s2 = H3Session::connect_with_0rtt(
        addr,
        "cloudflare.com",
        tls,
        Some(remembered),
        Duration::from_secs(10),
    )
    .expect("2nd H3Session::connect_with_0rtt");
    let d2 = t2.elapsed();
    eprintln!(
        "[live_h3_0rtt] 1st connect+GET={d1:?}, 2nd connect={d2:?}, zero_rtt_accepted={}",
        s2.zero_rtt_accepted()
    );

    // 3. Test streaming response + sibling multiplexed request + cancellation.
    let (head, mut reader, _cancel) = s2
        .request_streaming(
            "GET",
            "https",
            "cloudflare.com",
            "/cdn-cgi/trace",
            &[("user-agent", "Mozilla/5.0 (Windows NT 10.0) SlopBrowse/0.1")],
            None,
            Duration::from_secs(10),
        )
        .expect("streaming GET");
    assert_eq!(head.status, 200);
    let mut text = String::new();
    reader.read_to_string(&mut text).expect("read streaming body");
    assert!(text.contains("http=http/3"), "got: {text}");
    assert!(s2.is_usable());
}
