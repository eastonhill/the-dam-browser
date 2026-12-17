//! QUIC Packet Headers, Packet Protection, and Header Protection (RFC 9000 §17, RFC 9001 §5).

use crate::QuicError;
use crate::varint::{Reader, encode_varint, encode_varint_2};
use rustls::Side;
use rustls::quic::{DirectionalKeys, Keys, Version};

pub const QUIC_VERSION_1: u32 = 0x0000_0001;
pub const AEAD_TAG_LEN: usize = 16;
pub const MIN_INITIAL_DATAGRAM: usize = 1200;

/// Packet number spaces (RFC 9000 §12.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PnSpace {
    Initial = 0,
    Handshake = 1,
    AppData = 2,
}

impl PnSpace {
    pub const ALL: [PnSpace; 3] = [PnSpace::Initial, PnSpace::Handshake, PnSpace::AppData];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketType {
    Initial,
    ZeroRtt,
    Handshake,
    Retry,
    VersionNegotiation,
    Short,
}

/// Decrypted incoming QUIC packet.
#[derive(Debug)]
pub struct DecryptedPacket {
    pub ty: PacketType,
    pub space: PnSpace,
    pub dcid: Vec<u8>,
    pub scid: Vec<u8>,
    pub token: Vec<u8>,
    pub pn: u64,
    pub key_phase: bool,
    pub payload: Vec<u8>,
}

/// Result of parsing the unprotected portion of one packet inside a UDP datagram.
#[derive(Debug)]
pub enum RawPacket<'a> {
    VersionNegotiation {
        dcid: &'a [u8],
        scid: &'a [u8],
        versions: Vec<u32>,
    },
    Retry {
        dcid: &'a [u8],
        scid: &'a [u8],
        token: &'a [u8],
        integrity_tag: [u8; 16],
    },
    Protected {
        ty: PacketType,
        space: PnSpace,
        dcid: &'a [u8],
        scid: &'a [u8],
        token: &'a [u8],
        /// Offset of the encrypted Packet Number field inside `raw`.
        pn_offset: usize,
        /// Full slice of this single packet inside the UDP datagram.
        raw: &'a [u8],
    },
}

/// Derive RFC 9001 §5.2 Initial keys for QUIC v1 using rustls's built-in AES-128-GCM suite.
pub fn initial_keys(client_dcid: &[u8], side: Side) -> Keys {
    let suite = rustls::crypto::ring::cipher_suite::TLS13_AES_128_GCM_SHA256
        .tls13()
        .expect("TLS13_AES_128_GCM_SHA256 is TLS 1.3")
        .quic_suite()
        .expect("AES-128-GCM supports QUIC");
    suite.keys(client_dcid, side, Version::V1)
}

/// Decode a truncated packet number per RFC 9000 Appendix A.3.
pub fn decode_pn(largest_pn: Option<u64>, truncated_pn: u64, pn_nbits: usize) -> u64 {
    let expected_pn = largest_pn.map_or(0, |l| l + 1);
    let pn_win = 1u64 << pn_nbits;
    let pn_hwin = pn_win / 2;
    let pn_mask = pn_win - 1;
    let candidate = (expected_pn & !pn_mask) | truncated_pn;
    if candidate + pn_hwin <= expected_pn && candidate < (1u64 << 62) - pn_win {
        candidate + pn_win
    } else if candidate > expected_pn + pn_hwin && candidate >= pn_win {
        candidate - pn_win
    } else {
        candidate
    }
}

/// Choose minimal packet number byte length (1..=4) per RFC 9000 §17.1.
pub fn pn_len_for(pn: u64, largest_acked: Option<u64>) -> usize {
    let num_unacked = match largest_acked {
        Some(acked) => pn.saturating_sub(acked).max(1),
        None => pn + 1,
    };
    let min_bits = 64 - (num_unacked * 2).leading_zeros() as usize;
    ((min_bits + 7) / 8).clamp(1, 4)
}

/// Split a UDP datagram into coalesced QUIC packets (RFC 9000 §12.2).
/// `local_cid_len` is required to parse Short Header (1-RTT) packets.
pub fn split_datagram<'a>(
    mut datagram: &'a [u8],
    local_cid_len: usize,
) -> Vec<Result<RawPacket<'a>, QuicError>> {
    let mut out = Vec::new();
    while !datagram.is_empty() {
        let first = datagram[0];
        if (first & 0x80) != 0 {
            // Long Header (RFC 9000 §17.2)
            let mut r = Reader::new(datagram);
            let Ok(first_b) = r.read_u8() else { break };
            let Ok(version) = r.read_u32() else {
                out.push(Err(QuicError::UnexpectedEof));
                break;
            };
            let Ok(dcid_len) = r.read_u8() else {
                out.push(Err(QuicError::UnexpectedEof));
                break;
            };
            let Ok(dcid) = r.read_bytes(dcid_len as usize) else {
                out.push(Err(QuicError::UnexpectedEof));
                break;
            };
            let Ok(scid_len) = r.read_u8() else {
                out.push(Err(QuicError::UnexpectedEof));
                break;
            };
            let Ok(scid) = r.read_bytes(scid_len as usize) else {
                out.push(Err(QuicError::UnexpectedEof));
                break;
            };

            if version == 0 {
                // Version Negotiation (RFC 9000 §17.2.1) — consumes rest of datagram.
                let mut versions = Vec::new();
                while r.remaining() >= 4 {
                    if let Ok(v) = r.read_u32() {
                        versions.push(v);
                    }
                }
                out.push(Ok(RawPacket::VersionNegotiation {
                    dcid,
                    scid,
                    versions,
                }));
                break;
            }
            if version != QUIC_VERSION_1 {
                out.push(Err(QuicError::Protocol(format!(
                    "unsupported QUIC version 0x{version:08x}"
                ))));
                break;
            }

            let long_ty = (first_b >> 4) & 0x03;
            match long_ty {
                0x03 => {
                    // Retry packet (RFC 9000 §17.2.5) — consumes rest of datagram.
                    if r.remaining() < 16 {
                        out.push(Err(QuicError::UnexpectedEof));
                        break;
                    }
                    let token_len = r.remaining() - 16;
                    let token = r.read_bytes(token_len).unwrap();
                    let tag_slice = r.read_bytes(16).unwrap();
                    let mut integrity_tag = [0u8; 16];
                    integrity_tag.copy_from_slice(tag_slice);
                    out.push(Ok(RawPacket::Retry {
                        dcid,
                        scid,
                        token,
                        integrity_tag,
                    }));
                    break;
                }
                0x00 | 0x01 | 0x02 => {
                    let (ty, space) = match long_ty {
                        0x00 => (PacketType::Initial, PnSpace::Initial),
                        0x01 => (PacketType::ZeroRtt, PnSpace::AppData),
                        _ => (PacketType::Handshake, PnSpace::Handshake),
                    };
                    let token = if ty == PacketType::Initial {
                        match r.read_varint_bytes() {
                            Ok(t) => t,
                            Err(e) => {
                                out.push(Err(e));
                                break;
                            }
                        }
                    } else {
                        &[]
                    };
                    let payload_len = match r.read_varint() {
                        Ok(l) => l as usize,
                        Err(e) => {
                            out.push(Err(e));
                            break;
                        }
                    };
                    let pn_offset = r.pos();
                    let pkt_end = match pn_offset.checked_add(payload_len) {
                        Some(e) if e <= datagram.len() => e,
                        _ => {
                            out.push(Err(QuicError::UnexpectedEof));
                            break;
                        }
                    };
                    out.push(Ok(RawPacket::Protected {
                        ty,
                        space,
                        dcid,
                        scid,
                        token,
                        pn_offset,
                        raw: &datagram[..pkt_end],
                    }));
                    datagram = &datagram[pkt_end..];
                }
                _ => unreachable!(),
            }
        } else {
            // Short Header (1-RTT, RFC 9000 §17.3) — always the last packet in a datagram.
            if datagram.len() < 1 + local_cid_len + 4 + AEAD_TAG_LEN {
                // Might be trailing zero padding after a coalesced long-header packet.
                if datagram.iter().all(|&b| b == 0) {
                    break;
                }
                out.push(Err(QuicError::UnexpectedEof));
                break;
            }
            let dcid = &datagram[1..1 + local_cid_len];
            let pn_offset = 1 + local_cid_len;
            out.push(Ok(RawPacket::Protected {
                ty: PacketType::Short,
                space: PnSpace::AppData,
                dcid,
                scid: &[],
                token: &[],
                pn_offset,
                raw: datagram,
            }));
            break;
        }
    }
    out
}

/// Remove header protection and AEAD-decrypt one protected packet.
pub fn decrypt_packet(
    raw_pkt: &RawPacket<'_>,
    keys: &DirectionalKeys,
    largest_pn: Option<u64>,
) -> Result<DecryptedPacket, QuicError> {
    let RawPacket::Protected {
        ty,
        space,
        dcid,
        scid,
        token,
        pn_offset,
        raw,
    } = *raw_pkt
    else {
        return Err(QuicError::Protocol("not a protected packet".into()));
    };

    let sample_len = keys.header.sample_len();
    let sample_offset = pn_offset + 4;
    if raw.len() < sample_offset + sample_len || sample_len > 32 {
        return Err(QuicError::Crypto("packet too short for HP sample".into()));
    }

    let mut buf = raw.to_vec();
    let mut sample_arr = [0u8; 32];
    sample_arr[..sample_len].copy_from_slice(&raw[sample_offset..sample_offset + sample_len]);
    let sample = &sample_arr[..sample_len];

    // Unprotect first byte and up to 4 PN bytes using rustls's HeaderProtectionKey.
    // Note: rustls decrypt_in_place unmasks `first` first, then uses the unmasked PN length
    // in `first & 0x03` to unmask the exact PN bytes if we pass 4 bytes — let's check:
    // rustls `decrypt_in_place` expects `packet_number` slice of length `(first_unmasked & 3) + 1`,
    // OR length 4! Let's check: pass a 4-byte slice? Actually rustls checks `packet_number.len()`
    // so let's unmask `first` with a 1-byte dummy or pass the 4-byte slice carefully!
    // Wait: let's unmask `first` first using a 4-byte copy to read `pn_len`, then call
    // `decrypt_in_place` with the exact `pn_len` slice!
    let mut probe_first = buf[0];
    let mut probe_pn = [buf[pn_offset], buf[pn_offset + 1], buf[pn_offset + 2], buf[pn_offset + 3]];
    keys.header
        .decrypt_in_place(&sample, &mut probe_first, &mut probe_pn)
        .map_err(|e| QuicError::Crypto(format!("HP decrypt failed: {e}")))?;

    let pn_len = ((probe_first & 0x03) as usize) + 1;
    let key_phase = ty == PacketType::Short && ((probe_first & 0x04) != 0);

    // Apply unmasked first byte and exact `pn_len` bytes into `buf`.
    buf[0] = probe_first;
    buf[pn_offset..pn_offset + pn_len].copy_from_slice(&probe_pn[..pn_len]);

    let mut trunc_pn = 0u64;
    for &b in &buf[pn_offset..pn_offset + pn_len] {
        trunc_pn = (trunc_pn << 8) | (b as u64);
    }
    let pn = decode_pn(largest_pn, trunc_pn, pn_len * 8);

    let header_len = pn_offset + pn_len;
    if buf.len() < header_len + AEAD_TAG_LEN {
        return Err(QuicError::Crypto("packet too short for AEAD tag".into()));
    }
    let (header, payload_and_tag) = buf.split_at_mut(header_len);
    let plaintext = keys
        .packet
        .decrypt_in_place(pn, header, payload_and_tag)
        .map_err(|e| QuicError::Crypto(format!("AEAD decrypt failed (pn={pn}): {e}")))?;

    Ok(DecryptedPacket {
        ty,
        space,
        dcid: dcid.to_vec(),
        scid: scid.to_vec(),
        token: token.to_vec(),
        pn,
        key_phase,
        payload: plaintext.to_vec(),
    })
}

/// Build and protect a QUIC Long Header packet (Initial or Handshake).
pub fn encrypt_long_packet(
    ty: PacketType,
    dcid: &[u8],
    scid: &[u8],
    token: &[u8],
    pn: u64,
    largest_acked: Option<u64>,
    plaintext: &[u8],
    keys: &DirectionalKeys,
    pad_to_min_len: usize,
) -> Result<Vec<u8>, QuicError> {
    let pn_len = pn_len_for(pn, largest_acked);
    let type_bits = match ty {
        PacketType::Initial => 0x00,
        PacketType::ZeroRtt => 0x01,
        PacketType::Handshake => 0x02,
        _ => return Err(QuicError::Protocol("not a long packet type".into())),
    };
    let first = 0x80 | 0x40 | (type_bits << 4) | ((pn_len as u8) - 1);

    let mut header = Vec::with_capacity(64);
    header.push(first);
    header.extend_from_slice(&QUIC_VERSION_1.to_be_bytes());
    header.push(dcid.len() as u8);
    header.extend_from_slice(dcid);
    header.push(scid.len() as u8);
    header.extend_from_slice(scid);
    if ty == PacketType::Initial {
        encode_varint(token.len() as u64, &mut header);
        header.extend_from_slice(token);
    }

    // Ensure payload + pn_len >= 4 + sample_len - AEAD_TAG_LEN (RFC 9001 §5.4.2:
    // packet number + ciphertext must be at least 4 + 16 = 20 bytes so sample fits).
    let sample_len = keys.header.sample_len();
    let min_plain_for_sample = (4 + sample_len).saturating_sub(pn_len + AEAD_TAG_LEN);
    // Account for 2-byte Length varint + pn_len + AEAD_TAG_LEN in final packet size.
    let base_overhead = header.len() + 2 + pn_len + AEAD_TAG_LEN;
    let min_plain_for_pad = pad_to_min_len.saturating_sub(base_overhead);
    let target_plain_len = plaintext.len().max(min_plain_for_sample).max(min_plain_for_pad);

    let length_field = (pn_len + target_plain_len + AEAD_TAG_LEN) as u16;
    header.extend_from_slice(&encode_varint_2(length_field));

    let pn_offset = header.len();
    let pn_be = pn.to_be_bytes();
    header.extend_from_slice(&pn_be[8 - pn_len..]);

    let mut payload = Vec::with_capacity(target_plain_len + AEAD_TAG_LEN);
    payload.extend_from_slice(plaintext);
    payload.resize(target_plain_len, 0); // PADDING frames (0x00)

    let tag = keys
        .packet
        .encrypt_in_place(pn, &header, &mut payload)
        .map_err(|e| QuicError::Crypto(format!("AEAD encrypt failed: {e}")))?;
    payload.extend_from_slice(tag.as_ref());

    let mut out = header;
    out.extend_from_slice(&payload);

    let sample_offset = pn_offset + 4;
    let mut sample_arr = [0u8; 32];
    sample_arr[..sample_len].copy_from_slice(&out[sample_offset..sample_offset + sample_len]);
    let (head, rest) = out.split_at_mut(pn_offset);
    keys.header
        .encrypt_in_place(&sample_arr[..sample_len], &mut head[0], &mut rest[..pn_len])
        .map_err(|e| QuicError::Crypto(format!("HP encrypt failed: {e}")))?;

    Ok(out)
}

/// Build and protect a QUIC Short Header (1-RTT) packet.
pub fn encrypt_short_packet(
    dcid: &[u8],
    pn: u64,
    largest_acked: Option<u64>,
    key_phase: bool,
    plaintext: &[u8],
    keys: &DirectionalKeys,
) -> Result<Vec<u8>, QuicError> {
    let pn_len = pn_len_for(pn, largest_acked);
    let first = 0x40 | (if key_phase { 0x04 } else { 0 }) | ((pn_len as u8) - 1);

    let mut header = Vec::with_capacity(1 + dcid.len() + pn_len);
    header.push(first);
    header.extend_from_slice(dcid);
    let pn_offset = header.len();
    let pn_be = pn.to_be_bytes();
    header.extend_from_slice(&pn_be[8 - pn_len..]);

    let sample_len = keys.header.sample_len();
    let min_plain_for_sample = (4 + sample_len).saturating_sub(pn_len + AEAD_TAG_LEN);
    let target_plain_len = plaintext.len().max(min_plain_for_sample);

    let mut payload = Vec::with_capacity(target_plain_len + AEAD_TAG_LEN);
    payload.extend_from_slice(plaintext);
    payload.resize(target_plain_len, 0);

    let tag = keys
        .packet
        .encrypt_in_place(pn, &header, &mut payload)
        .map_err(|e| QuicError::Crypto(format!("AEAD encrypt failed: {e}")))?;
    payload.extend_from_slice(tag.as_ref());

    let mut out = header;
    out.extend_from_slice(&payload);

    let sample_offset = pn_offset + 4;
    let mut sample_arr = [0u8; 32];
    sample_arr[..sample_len].copy_from_slice(&out[sample_offset..sample_offset + sample_len]);
    let (head, rest) = out.split_at_mut(pn_offset);
    keys.header
        .encrypt_in_place(&sample_arr[..sample_len], &mut head[0], &mut rest[..pn_len])
        .map_err(|e| QuicError::Crypto(format!("HP encrypt failed: {e}")))?;

    Ok(out)
}
