# `slop_quic`

QUIC v1 (RFC 9000 / 9001 / 9002), QPACK (RFC 9204), and HTTP/3 (RFC 9114)
implemented from scratch in Rust on top of `rustls::quic` (zero extra external
dependencies beyond `rustls` and `webpki-roots` already used by `slop_net`).

## What is implemented

- **QUIC v1 framing & transport (`varint.rs`, `frame.rs`, `packet.rs`, `transport_params.rs`)**:
  variable-length integers (RFC 9000 §16), all core transport frames, Long/Short
  headers, coalesced UDP datagrams, RFC 9000 §14.1 1200-byte client Initial
  padding, negotiated 1350-byte 1-RTT payload MTU, Retry token & CID re-keying,
  Version Negotiation detection, AEAD + Header Protection, 1-RTT Key Phase
  updates, and TLS 1.3 session resumption + QUIC 0-RTT early data (RFC 9001 §4.6)
  with automatic 1-RTT rejection replay.
- **Loss recovery & congestion control (`recovery.rs`)**:
  three packet number spaces (`Initial`, `Handshake`, `AppData`), RFC 9002 RTT
  estimation, multi-range ACK generation with RFC 9000 §13.2.2 delayed ACK +
  piggybacking + immediate gap/out-of-order ACK, packet-threshold (3) &
  time-threshold (9/8 RTT) loss detection, PTO backoff, and NewReno congestion
  control (`INITIAL_WINDOW = 14720` per RFC 9002 §7.2).
- **Streams & flow control (`stream.rs`, `conn.rs`)**:
  bidirectional & unidirectional streams, out-of-order reassembly, lost-frame
  retransmission, `MAX_STREAMS` tracking, round-robin outgoing stream scheduling,
  active `DATA_BLOCKED`/`STREAM_DATA_BLOCKED` replies, negotiated idle timeout,
  and 16 MiB / 4 MiB automatic `MAX_DATA` / `MAX_STREAM_DATA` window updates.
- **QPACK (`qpack.rs`)**:
  full 99-entry RFC 9204 Appendix A static table, RFC 7541 Huffman codec,
  prefix integers, static/literal field encoding, and full dynamic-table decoder.
- **HTTP/3 (`h3.rs`)**:
  control stream + `SETTINGS`, QPACK uni streams, `HEADERS` / `DATA` / `GOAWAY`
  framing, streaming `H3StreamDecoder` (zero-double-buffering `DATA` frames),
  GREASE unknown-frame skipping, thread-safe multiplexed `H3Session` with
  sub-millisecond loopback `WakeHandle`, and true incremental streaming responses
  (`H3Session::request_streaming` -> `H3BodyReader` + `H3StreamCancel`) with
  native per-stream QUIC backpressure. Wired into `slop_net` with singleflight
  per-origin sessions, zero-stall background upgrade when HTTP/2 is warm,
  dual-stack IPv4/IPv6 fallback, sealed `altsvc.tsv` persistence, `preconnect`,
  and RFC 9114 §4.3 `421` fallback.

## Environment switches

- `SLOP_H3=0` — disable HTTP/3 in `slop_net` (stay on HTTP/2 / HTTP/1.1).
- `SLOP_H3=force` — attempt HTTP/3 even before seeing an `Alt-Svc` header.
- `SLOP_DEBUG_H3=1` — log QUIC handshakes, `Alt-Svc` upgrades, connection reuse,
  and fallbacks to stderr.
