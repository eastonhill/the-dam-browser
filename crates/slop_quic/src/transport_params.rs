//! QUIC Transport Parameters (RFC 9000 §18).

use crate::QuicError;
use crate::varint::{Reader, encode_varint};

pub const TP_ORIGINAL_DEST_CID: u64 = 0x00;
pub const TP_MAX_IDLE_TIMEOUT: u64 = 0x01;
pub const TP_STATELESS_RESET_TOKEN: u64 = 0x02;
pub const TP_MAX_UDP_PAYLOAD_SIZE: u64 = 0x03;
pub const TP_INITIAL_MAX_DATA: u64 = 0x04;
pub const TP_INITIAL_MAX_STREAM_DATA_BIDI_LOCAL: u64 = 0x05;
pub const TP_INITIAL_MAX_STREAM_DATA_BIDI_REMOTE: u64 = 0x06;
pub const TP_INITIAL_MAX_STREAM_DATA_UNI: u64 = 0x07;
pub const TP_INITIAL_MAX_STREAMS_BIDI: u64 = 0x08;
pub const TP_INITIAL_MAX_STREAMS_UNI: u64 = 0x09;
pub const TP_ACK_DELAY_EXPONENT: u64 = 0x0a;
pub const TP_MAX_ACK_DELAY: u64 = 0x0b;
pub const TP_DISABLE_ACTIVE_MIGRATION: u64 = 0x0c;
pub const TP_ACTIVE_CONNECTION_ID_LIMIT: u64 = 0x0e;
pub const TP_INITIAL_SOURCE_CID: u64 = 0x0f;
pub const TP_RETRY_SOURCE_CID: u64 = 0x10;

#[derive(Clone, Debug)]
pub struct TransportParams {
    pub original_dest_cid: Option<Vec<u8>>,
    pub max_idle_timeout: u64,
    pub max_udp_payload_size: u64,
    pub initial_max_data: u64,
    pub initial_max_stream_data_bidi_local: u64,
    pub initial_max_stream_data_bidi_remote: u64,
    pub initial_max_stream_data_uni: u64,
    pub initial_max_streams_bidi: u64,
    pub initial_max_streams_uni: u64,
    pub ack_delay_exponent: u64,
    pub max_ack_delay: u64,
    pub disable_active_migration: bool,
    pub active_connection_id_limit: u64,
    pub initial_source_cid: Option<Vec<u8>>,
    pub retry_source_cid: Option<Vec<u8>>,
    pub stateless_reset_token: Option<[u8; 16]>,
}

impl Default for TransportParams {
    fn default() -> Self {
        Self {
            original_dest_cid: None,
            max_idle_timeout: 30_000, // 30s
            max_udp_payload_size: 1472,
            initial_max_data: 16 * 1024 * 1024,
            initial_max_stream_data_bidi_local: 4 * 1024 * 1024,
            initial_max_stream_data_bidi_remote: 1024 * 1024,
            initial_max_stream_data_uni: 256 * 1024,
            initial_max_streams_bidi: 100,
            initial_max_streams_uni: 100,
            ack_delay_exponent: 3,
            max_ack_delay: 25,
            disable_active_migration: true,
            active_connection_id_limit: 4,
            initial_source_cid: None,
            retry_source_cid: None,
            stateless_reset_token: None,
        }
    }
}

fn push_varint_param(id: u64, val: u64, out: &mut Vec<u8>) {
    let mut tmp = Vec::with_capacity(8);
    encode_varint(val, &mut tmp);
    encode_varint(id, out);
    encode_varint(tmp.len() as u64, out);
    out.extend_from_slice(&tmp);
}

fn push_bytes_param(id: u64, bytes: &[u8], out: &mut Vec<u8>) {
    encode_varint(id, out);
    encode_varint(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

impl TransportParams {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(128);
        if let Some(ref cid) = self.original_dest_cid {
            push_bytes_param(TP_ORIGINAL_DEST_CID, cid, &mut out);
        }
        if self.max_idle_timeout != 0 {
            push_varint_param(TP_MAX_IDLE_TIMEOUT, self.max_idle_timeout, &mut out);
        }
        if self.max_udp_payload_size != 65527 {
            push_varint_param(TP_MAX_UDP_PAYLOAD_SIZE, self.max_udp_payload_size, &mut out);
        }
        if self.initial_max_data != 0 {
            push_varint_param(TP_INITIAL_MAX_DATA, self.initial_max_data, &mut out);
        }
        if self.initial_max_stream_data_bidi_local != 0 {
            push_varint_param(
                TP_INITIAL_MAX_STREAM_DATA_BIDI_LOCAL,
                self.initial_max_stream_data_bidi_local,
                &mut out,
            );
        }
        if self.initial_max_stream_data_bidi_remote != 0 {
            push_varint_param(
                TP_INITIAL_MAX_STREAM_DATA_BIDI_REMOTE,
                self.initial_max_stream_data_bidi_remote,
                &mut out,
            );
        }
        if self.initial_max_stream_data_uni != 0 {
            push_varint_param(
                TP_INITIAL_MAX_STREAM_DATA_UNI,
                self.initial_max_stream_data_uni,
                &mut out,
            );
        }
        if self.initial_max_streams_bidi != 0 {
            push_varint_param(
                TP_INITIAL_MAX_STREAMS_BIDI,
                self.initial_max_streams_bidi,
                &mut out,
            );
        }
        if self.initial_max_streams_uni != 0 {
            push_varint_param(
                TP_INITIAL_MAX_STREAMS_UNI,
                self.initial_max_streams_uni,
                &mut out,
            );
        }
        if self.ack_delay_exponent != 3 {
            push_varint_param(TP_ACK_DELAY_EXPONENT, self.ack_delay_exponent, &mut out);
        }
        if self.max_ack_delay != 25 {
            push_varint_param(TP_MAX_ACK_DELAY, self.max_ack_delay, &mut out);
        }
        if self.disable_active_migration {
            push_bytes_param(TP_DISABLE_ACTIVE_MIGRATION, &[], &mut out);
        }
        if self.active_connection_id_limit != 2 {
            push_varint_param(
                TP_ACTIVE_CONNECTION_ID_LIMIT,
                self.active_connection_id_limit,
                &mut out,
            );
        }
        if let Some(ref cid) = self.initial_source_cid {
            push_bytes_param(TP_INITIAL_SOURCE_CID, cid, &mut out);
        }
        if let Some(ref cid) = self.retry_source_cid {
            push_bytes_param(TP_RETRY_SOURCE_CID, cid, &mut out);
        }
        if let Some(ref tok) = self.stateless_reset_token {
            push_bytes_param(TP_STATELESS_RESET_TOKEN, tok, &mut out);
        }
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self, QuicError> {
        // RFC 9000 §18.2 defaults when omitted by peer:
        let mut tp = Self {
            original_dest_cid: None,
            max_idle_timeout: 0,
            max_udp_payload_size: 65527,
            initial_max_data: 0,
            initial_max_stream_data_bidi_local: 0,
            initial_max_stream_data_bidi_remote: 0,
            initial_max_stream_data_uni: 0,
            initial_max_streams_bidi: 0,
            initial_max_streams_uni: 0,
            ack_delay_exponent: 3,
            max_ack_delay: 25,
            disable_active_migration: false,
            active_connection_id_limit: 2,
            initial_source_cid: None,
            retry_source_cid: None,
            stateless_reset_token: None,
        };
        let mut r = Reader::new(buf);
        while !r.is_empty() {
            let id = r.read_varint()?;
            let val = r.read_varint_bytes()?;
            let mut vr = Reader::new(val);
            match id {
                TP_ORIGINAL_DEST_CID => tp.original_dest_cid = Some(val.to_vec()),
                TP_MAX_IDLE_TIMEOUT => tp.max_idle_timeout = vr.read_varint()?,
                TP_STATELESS_RESET_TOKEN => {
                    if val.len() != 16 {
                        return Err(QuicError::Protocol("invalid stateless_reset_token len".into()));
                    }
                    let mut arr = [0u8; 16];
                    arr.copy_from_slice(val);
                    tp.stateless_reset_token = Some(arr);
                }
                TP_MAX_UDP_PAYLOAD_SIZE => {
                    let v = vr.read_varint()?;
                    if v < 1200 {
                        return Err(QuicError::Protocol("max_udp_payload_size < 1200".into()));
                    }
                    tp.max_udp_payload_size = v;
                }
                TP_INITIAL_MAX_DATA => tp.initial_max_data = vr.read_varint()?,
                TP_INITIAL_MAX_STREAM_DATA_BIDI_LOCAL => {
                    tp.initial_max_stream_data_bidi_local = vr.read_varint()?
                }
                TP_INITIAL_MAX_STREAM_DATA_BIDI_REMOTE => {
                    tp.initial_max_stream_data_bidi_remote = vr.read_varint()?
                }
                TP_INITIAL_MAX_STREAM_DATA_UNI => {
                    tp.initial_max_stream_data_uni = vr.read_varint()?
                }
                TP_INITIAL_MAX_STREAMS_BIDI => tp.initial_max_streams_bidi = vr.read_varint()?,
                TP_INITIAL_MAX_STREAMS_UNI => tp.initial_max_streams_uni = vr.read_varint()?,
                TP_ACK_DELAY_EXPONENT => {
                    let v = vr.read_varint()?;
                    if v > 20 {
                        return Err(QuicError::Protocol("ack_delay_exponent > 20".into()));
                    }
                    tp.ack_delay_exponent = v;
                }
                TP_MAX_ACK_DELAY => {
                    let v = vr.read_varint()?;
                    if v >= (1 << 14) {
                        return Err(QuicError::Protocol("max_ack_delay >= 2^14".into()));
                    }
                    tp.max_ack_delay = v;
                }
                TP_DISABLE_ACTIVE_MIGRATION => {
                    if !val.is_empty() {
                        return Err(QuicError::Protocol("disable_active_migration non-empty".into()));
                    }
                    tp.disable_active_migration = true;
                }
                TP_ACTIVE_CONNECTION_ID_LIMIT => {
                    let v = vr.read_varint()?;
                    if v < 2 {
                        return Err(QuicError::Protocol("active_connection_id_limit < 2".into()));
                    }
                    tp.active_connection_id_limit = v;
                }
                TP_INITIAL_SOURCE_CID => tp.initial_source_cid = Some(val.to_vec()),
                TP_RETRY_SOURCE_CID => tp.retry_source_cid = Some(val.to_vec()),
                _ => {
                    // RFC 9000 §18.1: unknown transport parameters MUST be ignored.
                }
            }
        }
        Ok(tp)
    }
}
