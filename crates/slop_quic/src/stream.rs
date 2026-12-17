//! QUIC Stream State Machines, Reassembly, and Flow Control (RFC 9000 §2–§4).

use crate::QuicError;
use std::collections::{BTreeMap, VecDeque};

/// Stream ID bit masks (RFC 9000 §2.1):
/// - Bit 0: `0` = client-initiated, `1` = server-initiated
/// - Bit 1: `0` = bidirectional, `1` = unidirectional
#[inline]
pub fn is_client_initiated(id: u64) -> bool {
    (id & 0x01) == 0
}

#[inline]
pub fn is_bidi(id: u64) -> bool {
    (id & 0x02) == 0
}

/// Out-of-order byte stream reassembler (used for both CRYPTO and STREAM data).
#[derive(Default, Debug)]
pub struct RecvBuf {
    chunks: BTreeMap<u64, Vec<u8>>,
    pub read_offset: u64,
    pub max_offset: u64,
    pub fin_offset: Option<u64>,
    ready: VecDeque<u8>,
}

impl RecvBuf {
    pub fn push(&mut self, offset: u64, data: &[u8], fin: bool) -> Result<(), QuicError> {
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| QuicError::Protocol("stream offset overflow".into()))?;
        if let Some(fo) = self.fin_offset {
            if end > fo || (fin && end != fo) {
                return Err(QuicError::Protocol("inconsistent stream final size".into()));
            }
        } else if fin {
            if end < self.max_offset {
                return Err(QuicError::Protocol("FIN before received bytes".into()));
            }
            self.fin_offset = Some(end);
        }
        if end > self.max_offset {
            self.max_offset = end;
        }
        if end > self.read_offset && !data.is_empty() {
            let skip = self.read_offset.saturating_sub(offset) as usize;
            let eff_off = offset + skip as u64;
            let slice = &data[skip..];
            // Keep longest chunk if same start offset already exists.
            match self.chunks.get_mut(&eff_off) {
                Some(existing) if existing.len() >= slice.len() => {}
                Some(existing) => *existing = slice.to_vec(),
                None => {
                    self.chunks.insert(eff_off, slice.to_vec());
                }
            }
        }
        self.drain_contiguous();
        Ok(())
    }

    fn drain_contiguous(&mut self) {
        while let Some((&off, _)) = self.chunks.first_key_value() {
            if off > self.read_offset {
                break;
            }
            let chunk = self.chunks.remove(&off).unwrap();
            let overlap = (self.read_offset - off) as usize;
            if overlap < chunk.len() {
                self.ready.extend(&chunk[overlap..]);
                self.read_offset += (chunk.len() - overlap) as u64;
            }
        }
    }

    pub fn available(&self) -> usize {
        self.ready.len()
    }

    pub fn is_finished(&self) -> bool {
        self.fin_offset
            .map_or(false, |fo| self.read_offset >= fo && self.ready.is_empty())
    }

    pub fn fin_reached(&self) -> bool {
        self.fin_offset.map_or(false, |fo| self.read_offset >= fo)
    }

    pub fn take_all(&mut self) -> Vec<u8> {
        self.ready.drain(..).collect()
    }

    pub fn read(&mut self, max: usize) -> Vec<u8> {
        let n = max.min(self.ready.len());
        self.ready.drain(..n).collect()
    }

    pub fn peek_contiguous(&mut self) -> &[u8] {
        self.ready.make_contiguous()
    }

    pub fn consume(&mut self, n: usize) {
        let n = n.min(self.ready.len());
        self.ready.drain(..n);
    }
}

/// Outbound byte stream with flow-control window and lost-chunk retransmission queue.
#[derive(Debug)]
pub struct SendBuf {
    pub data: VecDeque<u8>,
    pub send_offset: u64,
    pub max_data: u64,
    pub fin_queued: bool,
    pub fin_sent: bool,
    pub retransmit: VecDeque<(u64, Vec<u8>, bool)>,
}

impl SendBuf {
    pub fn new(initial_max_data: u64) -> Self {
        Self {
            data: VecDeque::new(),
            send_offset: 0,
            max_data: initial_max_data,
            fin_queued: false,
            fin_sent: false,
            retransmit: VecDeque::new(),
        }
    }

    pub fn write(&mut self, bytes: &[u8]) {
        self.data.extend(bytes);
    }

    pub fn finish(&mut self) {
        self.fin_queued = true;
    }

    pub fn queue_retransmit(&mut self, offset: u64, data: Vec<u8>, fin: bool) {
        self.retransmit.push_back((offset, data, fin));
    }

    pub fn has_pending(&self) -> bool {
        !self.retransmit.is_empty()
            || !self.data.is_empty()
            || (self.fin_queued && !self.fin_sent)
    }

    /// Pop next chunk up to `max_len` bytes, respecting stream & connection windows.
    /// Returns `(offset, chunk, fin, new_bytes_consumed_from_conn_window)`.
    pub fn next_chunk(
        &mut self,
        max_len: usize,
        conn_avail: u64,
    ) -> Option<(u64, Vec<u8>, bool, u64)> {
        // 1. Retransmissions do not consume new flow-control credit.
        if let Some((off, mut chunk, fin)) = self.retransmit.pop_front() {
            if chunk.len() <= max_len {
                return Some((off, chunk, fin, 0));
            }
            let rest = chunk.split_off(max_len);
            let next_off = off + chunk.len() as u64;
            self.retransmit.push_front((next_off, rest, fin));
            return Some((off, chunk, false, 0));
        }

        // 2. Fresh stream bytes (subject to stream + connection flow control).
        let stream_avail = self.max_data.saturating_sub(self.send_offset);
        let allowed = (max_len as u64).min(stream_avail).min(conn_avail) as usize;

        if !self.data.is_empty() {
            if allowed == 0 {
                return None;
            }
            let take = allowed.min(self.data.len());
            let chunk: Vec<u8> = self.data.drain(..take).collect();
            let off = self.send_offset;
            self.send_offset += take as u64;
            let fin = self.fin_queued && self.data.is_empty();
            if fin {
                self.fin_sent = true;
            }
            return Some((off, chunk, fin, take as u64));
        }

        // 3. Bare FIN frame (0 bytes, allowed even if window == 0).
        if self.fin_queued && !self.fin_sent {
            self.fin_sent = true;
            return Some((self.send_offset, Vec::new(), true, 0));
        }

        None
    }
}

/// Complete state of a single QUIC stream.
pub struct StreamState {
    pub id: u64,
    pub send: SendBuf,
    pub recv: RecvBuf,
    pub recv_max_data: u64,
    pub recv_window_size: u64,
    pub recv_consumed: u64,
    pub reset_error: Option<u64>,
    pub stop_sending_error: Option<u64>,
}

impl StreamState {
    pub fn new(id: u64, peer_max_data: u64, local_recv_window: u64) -> Self {
        Self {
            id,
            send: SendBuf::new(peer_max_data),
            recv: RecvBuf::default(),
            recv_max_data: local_recv_window,
            recv_window_size: local_recv_window,
            recv_consumed: 0,
            reset_error: None,
            stop_sending_error: None,
        }
    }

    /// Check if we should send a `MAX_STREAM_DATA` update after reading bytes.
    pub fn maybe_advance_recv_window(&mut self) -> Option<u64> {
        if self.recv.fin_offset.is_some() {
            return None;
        }
        let target = self.recv_consumed + self.recv_window_size;
        if target >= self.recv_max_data + self.recv_window_size / 2 {
            self.recv_max_data = target;
            Some(target)
        } else {
            None
        }
    }
}
