//! QUIC Frame Encoding and Decoding (RFC 9000 §19).

use crate::QuicError;
use crate::varint::{Reader, encode_varint};

/// Inclusive packet-number range `[start, end]` acknowledged by an ACK frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AckRange {
    pub start: u64,
    pub end: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Frame {
    Padding(usize),
    Ping,
    Ack {
        largest: u64,
        delay: u64,
        ranges: Vec<AckRange>,
        ecn: Option<(u64, u64, u64)>,
    },
    ResetStream {
        stream_id: u64,
        error_code: u64,
        final_size: u64,
    },
    StopSending {
        stream_id: u64,
        error_code: u64,
    },
    Crypto {
        offset: u64,
        data: Vec<u8>,
    },
    NewToken {
        token: Vec<u8>,
    },
    Stream {
        stream_id: u64,
        offset: u64,
        fin: bool,
        data: Vec<u8>,
    },
    MaxData(u64),
    MaxStreamData {
        stream_id: u64,
        max_data: u64,
    },
    MaxStreams {
        bidi: bool,
        max_streams: u64,
    },
    DataBlocked(u64),
    StreamDataBlocked {
        stream_id: u64,
        limit: u64,
    },
    StreamsBlocked {
        bidi: bool,
        limit: u64,
    },
    NewConnectionId {
        seq: u64,
        retire_prior_to: u64,
        cid: Vec<u8>,
        reset_token: [u8; 16],
    },
    RetireConnectionId(u64),
    PathChallenge([u8; 8]),
    PathResponse([u8; 8]),
    ConnectionClose {
        app: bool,
        error_code: u64,
        frame_type: u64,
        reason: Vec<u8>,
    },
    HandshakeDone,
    /// RFC 9221 DATAGRAM frame (ignored gracefully if received).
    Datagram(Vec<u8>),
}

impl Frame {
    /// RFC 9000 §12.4: whether this frame is ack-eliciting.
    pub fn is_ack_eliciting(&self) -> bool {
        !matches!(
            self,
            Frame::Padding(_) | Frame::Ack { .. } | Frame::ConnectionClose { .. }
        )
    }

    /// Encode this frame into `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Frame::Padding(n) => {
                out.resize(out.len() + *n, 0);
            }
            Frame::Ping => {
                out.push(0x01);
            }
            Frame::Ack {
                largest,
                delay,
                ranges,
                ecn,
            } => {
                // `ranges` must be sorted descending (highest range first) and non-empty.
                debug_assert!(!ranges.is_empty());
                out.push(if ecn.is_some() { 0x03 } else { 0x02 });
                let first = ranges[0];
                encode_varint(*largest, out);
                encode_varint(*delay, out);
                encode_varint((ranges.len() - 1) as u64, out);
                encode_varint(first.end - first.start, out);
                let mut prev_smallest = first.start;
                for r in &ranges[1..] {
                    // RFC 9000 §19.3.1: gap = prev_smallest - r.end - 2
                    let gap = prev_smallest.saturating_sub(r.end).saturating_sub(2);
                    encode_varint(gap, out);
                    encode_varint(r.end - r.start, out);
                    prev_smallest = r.start;
                }
                if let Some((ect0, ect1, ce)) = ecn {
                    encode_varint(*ect0, out);
                    encode_varint(*ect1, out);
                    encode_varint(*ce, out);
                }
            }
            Frame::ResetStream {
                stream_id,
                error_code,
                final_size,
            } => {
                out.push(0x04);
                encode_varint(*stream_id, out);
                encode_varint(*error_code, out);
                encode_varint(*final_size, out);
            }
            Frame::StopSending {
                stream_id,
                error_code,
            } => {
                out.push(0x05);
                encode_varint(*stream_id, out);
                encode_varint(*error_code, out);
            }
            Frame::Crypto { offset, data } => {
                out.push(0x06);
                encode_varint(*offset, out);
                encode_varint(data.len() as u64, out);
                out.extend_from_slice(data);
            }
            Frame::NewToken { token } => {
                out.push(0x07);
                encode_varint(token.len() as u64, out);
                out.extend_from_slice(token);
            }
            Frame::Stream {
                stream_id,
                offset,
                fin,
                data,
            } => {
                // Always set LEN bit (0x02) so multiple frames can share a packet cleanly.
                let mut ty = 0x08 | 0x02;
                if *offset != 0 {
                    ty |= 0x04;
                }
                if *fin {
                    ty |= 0x01;
                }
                out.push(ty);
                encode_varint(*stream_id, out);
                if *offset != 0 {
                    encode_varint(*offset, out);
                }
                encode_varint(data.len() as u64, out);
                out.extend_from_slice(data);
            }
            Frame::MaxData(max) => {
                out.push(0x10);
                encode_varint(*max, out);
            }
            Frame::MaxStreamData {
                stream_id,
                max_data,
            } => {
                out.push(0x11);
                encode_varint(*stream_id, out);
                encode_varint(*max_data, out);
            }
            Frame::MaxStreams { bidi, max_streams } => {
                out.push(if *bidi { 0x12 } else { 0x13 });
                encode_varint(*max_streams, out);
            }
            Frame::DataBlocked(limit) => {
                out.push(0x14);
                encode_varint(*limit, out);
            }
            Frame::StreamDataBlocked { stream_id, limit } => {
                out.push(0x15);
                encode_varint(*stream_id, out);
                encode_varint(*limit, out);
            }
            Frame::StreamsBlocked { bidi, limit } => {
                out.push(if *bidi { 0x16 } else { 0x17 });
                encode_varint(*limit, out);
            }
            Frame::NewConnectionId {
                seq,
                retire_prior_to,
                cid,
                reset_token,
            } => {
                out.push(0x18);
                encode_varint(*seq, out);
                encode_varint(*retire_prior_to, out);
                out.push(cid.len() as u8);
                out.extend_from_slice(cid);
                out.extend_from_slice(reset_token);
            }
            Frame::RetireConnectionId(seq) => {
                out.push(0x19);
                encode_varint(*seq, out);
            }
            Frame::PathChallenge(data) => {
                out.push(0x1a);
                out.extend_from_slice(data);
            }
            Frame::PathResponse(data) => {
                out.push(0x1b);
                out.extend_from_slice(data);
            }
            Frame::ConnectionClose {
                app,
                error_code,
                frame_type,
                reason,
            } => {
                out.push(if *app { 0x1d } else { 0x1c });
                encode_varint(*error_code, out);
                if !*app {
                    encode_varint(*frame_type, out);
                }
                encode_varint(reason.len() as u64, out);
                out.extend_from_slice(reason);
            }
            Frame::HandshakeDone => {
                out.push(0x1e);
            }
            Frame::Datagram(data) => {
                out.push(0x31);
                encode_varint(data.len() as u64, out);
                out.extend_from_slice(data);
            }
        }
    }

    /// Decode one frame from `r`.
    pub fn decode(r: &mut Reader<'_>) -> Result<Self, QuicError> {
        let ty = r.read_varint()?;
        match ty {
            0x00 => {
                let mut count = 1usize;
                while !r.is_empty() && r.rest()[0] == 0x00 {
                    let _ = r.read_u8()?;
                    count += 1;
                }
                Ok(Frame::Padding(count))
            }
            0x01 => Ok(Frame::Ping),
            0x02 | 0x03 => {
                let largest = r.read_varint()?;
                let delay = r.read_varint()?;
                let range_count = r.read_varint()?;
                let first_range = r.read_varint()?;
                if first_range > largest {
                    return Err(QuicError::Protocol("ACK first_range > largest".into()));
                }
                let mut ranges = Vec::with_capacity((range_count as usize).min(256) + 1);
                let mut smallest = largest - first_range;
                ranges.push(AckRange {
                    start: smallest,
                    end: largest,
                });
                for _ in 0..range_count {
                    let gap = r.read_varint()?;
                    let len = r.read_varint()?;
                    let end = smallest
                        .checked_sub(gap + 2)
                        .ok_or_else(|| QuicError::Protocol("ACK gap underflow".into()))?;
                    let start = end
                        .checked_sub(len)
                        .ok_or_else(|| QuicError::Protocol("ACK range underflow".into()))?;
                    ranges.push(AckRange { start, end });
                    smallest = start;
                }
                let ecn = if ty == 0x03 {
                    Some((r.read_varint()?, r.read_varint()?, r.read_varint()?))
                } else {
                    None
                };
                Ok(Frame::Ack {
                    largest,
                    delay,
                    ranges,
                    ecn,
                })
            }
            0x04 => Ok(Frame::ResetStream {
                stream_id: r.read_varint()?,
                error_code: r.read_varint()?,
                final_size: r.read_varint()?,
            }),
            0x05 => Ok(Frame::StopSending {
                stream_id: r.read_varint()?,
                error_code: r.read_varint()?,
            }),
            0x06 => {
                let offset = r.read_varint()?;
                let data = r.read_varint_bytes()?.to_vec();
                Ok(Frame::Crypto { offset, data })
            }
            0x07 => {
                let token = r.read_varint_bytes()?.to_vec();
                Ok(Frame::NewToken { token })
            }
            0x08..=0x0f => {
                let has_off = (ty & 0x04) != 0;
                let has_len = (ty & 0x02) != 0;
                let fin = (ty & 0x01) != 0;
                let stream_id = r.read_varint()?;
                let offset = if has_off { r.read_varint()? } else { 0 };
                let data = if has_len {
                    r.read_varint_bytes()?.to_vec()
                } else {
                    let rem = r.remaining();
                    r.read_bytes(rem)?.to_vec()
                };
                Ok(Frame::Stream {
                    stream_id,
                    offset,
                    fin,
                    data,
                })
            }
            0x10 => Ok(Frame::MaxData(r.read_varint()?)),
            0x11 => Ok(Frame::MaxStreamData {
                stream_id: r.read_varint()?,
                max_data: r.read_varint()?,
            }),
            0x12 | 0x13 => Ok(Frame::MaxStreams {
                bidi: ty == 0x12,
                max_streams: r.read_varint()?,
            }),
            0x14 => Ok(Frame::DataBlocked(r.read_varint()?)),
            0x15 => Ok(Frame::StreamDataBlocked {
                stream_id: r.read_varint()?,
                limit: r.read_varint()?,
            }),
            0x16 | 0x17 => Ok(Frame::StreamsBlocked {
                bidi: ty == 0x16,
                limit: r.read_varint()?,
            }),
            0x18 => {
                let seq = r.read_varint()?;
                let retire_prior_to = r.read_varint()?;
                let cid_len = r.read_u8()? as usize;
                if cid_len == 0 || cid_len > 20 {
                    return Err(QuicError::Protocol("invalid NEW_CONNECTION_ID length".into()));
                }
                let cid = r.read_bytes(cid_len)?.to_vec();
                let tok = r.read_bytes(16)?;
                let mut reset_token = [0u8; 16];
                reset_token.copy_from_slice(tok);
                Ok(Frame::NewConnectionId {
                    seq,
                    retire_prior_to,
                    cid,
                    reset_token,
                })
            }
            0x19 => Ok(Frame::RetireConnectionId(r.read_varint()?)),
            0x1a => {
                let b = r.read_bytes(8)?;
                let mut arr = [0u8; 8];
                arr.copy_from_slice(b);
                Ok(Frame::PathChallenge(arr))
            }
            0x1b => {
                let b = r.read_bytes(8)?;
                let mut arr = [0u8; 8];
                arr.copy_from_slice(b);
                Ok(Frame::PathResponse(arr))
            }
            0x1c | 0x1d => {
                let app = ty == 0x1d;
                let error_code = r.read_varint()?;
                let frame_type = if app { 0 } else { r.read_varint()? };
                let reason = r.read_varint_bytes()?.to_vec();
                Ok(Frame::ConnectionClose {
                    app,
                    error_code,
                    frame_type,
                    reason,
                })
            }
            0x1e => Ok(Frame::HandshakeDone),
            0x30 => {
                let rem = r.remaining();
                Ok(Frame::Datagram(r.read_bytes(rem)?.to_vec()))
            }
            0x31 => {
                let data = r.read_varint_bytes()?.to_vec();
                Ok(Frame::Datagram(data))
            }
            other => Err(QuicError::Protocol(format!("unknown QUIC frame type 0x{other:x}"))),
        }
    }

    /// Decode all frames in a decrypted QUIC packet payload.
    pub fn decode_all(payload: &[u8]) -> Result<Vec<Frame>, QuicError> {
        let mut r = Reader::new(payload);
        let mut frames = Vec::new();
        while !r.is_empty() {
            frames.push(Frame::decode(&mut r)?);
        }
        Ok(frames)
    }
}
