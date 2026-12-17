//! QUIC v1 Connection State Machine and UDP I/O (RFC 9000 / 9001 / 9002).

use crate::QuicError;
use crate::frame::Frame;
use crate::packet::{
    AEAD_TAG_LEN, MIN_INITIAL_DATAGRAM, PacketType, PnSpace, RawPacket, decrypt_packet,
    encrypt_long_packet, encrypt_short_packet, initial_keys, split_datagram,
};
use crate::recovery::{Recovery, RetransmitItem};
use crate::stream::{RecvBuf, SendBuf, StreamState, is_bidi, is_client_initiated};
use crate::transport_params::TransportParams;
use rustls::Side;
use rustls::quic::{
    ClientConnection, Connection as QuicTls, DirectionalKeys, KeyChange, Keys, PacketKeySet, Secrets,
    ServerConnection, Space as TlsSpace, Version,
};
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_UDP_PAYLOAD: usize = 1200;
/// Safe 1-RTT UDP payload size (fits standard 1500-byte Ethernet + IPv4/IPv6 + VPN overhead).
const APP_MAX_UDP_PAYLOAD: usize = 1350;
const LOCAL_CID_LEN: usize = 8;

/// Generate pseudo-random bytes for CIDs using Rust's OS-seeded `RandomState` + monotonic counter.
pub fn random_cid(len: usize) -> Vec<u8> {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);

    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        let s = RandomState::new();
        let mut h = s.build_hasher();
        h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        h.write_usize(&out as *const _ as usize);
        let v = h.finish().to_ne_bytes();
        let need = (len - out.len()).min(8);
        out.extend_from_slice(&v[..need]);
    }
    out
}

/// Pure sans-IO QUIC v1 connection state machine (drives both Client and Server).
pub struct QuicState {
    pub side: Side,
    pub tls: QuicTls,
    pub local_cid: Vec<u8>,
    pub remote_cid: Vec<u8>,
    pub orig_dcid: Vec<u8>,
    pub retry_token: Vec<u8>,
    pub retry_received: bool,
    pub initial_crypto_backup: Vec<u8>,

    pub local_params: TransportParams,
    pub peer_params: Option<TransportParams>,

    /// Encryption keys per Packet Number Space (Initial, Handshake, 1-RTT).
    pub keys: [Option<Keys>; 3],
    /// Optional 0-RTT early-data outbound keys (RFC 9001 §4.6).
    pub zero_rtt_keys: Option<DirectionalKeys>,
    pub zero_rtt_sent: bool,
    pub zero_rtt_accepted: bool,
    /// Backup of stream writes made while in 0-RTT, used for seamless 1-RTT replay if rejected.
    pub zero_rtt_backup: BTreeMap<u64, (Vec<u8>, bool)>,
    pub app_secrets: Option<Secrets>,
    pub prev_remote_app_key: Option<Box<dyn rustls::quic::PacketKey>>,
    pub key_phase: bool,
    pub local_key_phase: bool,

    /// CRYPTO stream buffers per Packet Number Space.
    pub crypto_recv: [RecvBuf; 3],
    pub crypto_send: [SendBuf; 3],

    /// Application streams (1-RTT).
    pub streams: BTreeMap<u64, StreamState>,
    pub next_bidi_stream_id: u64,
    pub next_uni_stream_id: u64,
    pub peer_max_streams_bidi: u64,
    pub peer_max_data: u64,
    pub sent_data_total: u64,
    pub local_max_data: u64,
    pub local_recv_consumed: u64,
    pub local_recv_window: u64,

    pub recovery: Recovery,
    pub rr_stream_cursor: u64,
    pub pending_control: VecDeque<Frame>,
    pub pending_out: VecDeque<Vec<u8>>,

    pub handshake_complete: bool,
    pub closed: bool,
    pub close_reason: Option<String>,
    pub last_activity: Instant,
    pub debug: bool,
}

impl QuicState {
    pub fn new_client(
        tls_config: Arc<rustls::ClientConfig>,
        server_name: &str,
        alpn: &[&[u8]],
        now: Instant,
    ) -> Result<Self, QuicError> {
        Self::new_client_with_0rtt(tls_config, server_name, alpn, None, now)
    }

    pub fn new_client_with_0rtt(
        tls_config: Arc<rustls::ClientConfig>,
        server_name: &str,
        alpn: &[&[u8]],
        remembered_peer_params: Option<TransportParams>,
        now: Instant,
    ) -> Result<Self, QuicError> {
        let local_cid = random_cid(LOCAL_CID_LEN);
        let orig_dcid = random_cid(8);

        let mut local_params = TransportParams::default();
        local_params.initial_source_cid = Some(local_cid.clone());
        let encoded_params = local_params.encode();

        let sni = rustls::pki_types::ServerName::try_from(server_name.to_string())
            .map_err(|e| QuicError::Tls(format!("invalid server name {server_name:?}: {e}")))?;
        let alpn_vecs: Vec<Vec<u8>> = alpn.iter().map(|p| p.to_vec()).collect();
        let client_tls =
            ClientConnection::new_with_alpn(tls_config, Version::V1, sni, encoded_params, alpn_vecs)
                .map_err(|e| QuicError::Tls(format!("rustls quic ClientConnection: {e}")))?;

        let (zero_rtt_keys, init_peer_max_data, init_peer_max_streams_bidi, init_peer_params) =
            if let Some(rp) = remembered_peer_params {
                if let Some(zkeys) = client_tls.zero_rtt_keys() {
                    let md = rp.initial_max_data;
                    let ms = rp.initial_max_streams_bidi;
                    (Some(zkeys), md, ms, Some(rp))
                } else {
                    (None, 0, 0, None)
                }
            } else {
                (None, 0, 0, None)
            };

        let init_keys = initial_keys(&orig_dcid, Side::Client);
        let local_max_data = local_params.initial_max_data;
        let debug = std::env::var_os("SLOP_DEBUG_H3").is_some();
        if debug && zero_rtt_keys.is_some() {
            eprintln!("[h3] Client enabling 0-RTT early data for {server_name}");
        }

        let mut st = Self {
            side: Side::Client,
            tls: QuicTls::Client(client_tls),
            local_cid,
            remote_cid: orig_dcid.clone(),
            orig_dcid,
            retry_token: Vec::new(),
            retry_received: false,
            initial_crypto_backup: Vec::new(),
            local_params,
            peer_params: init_peer_params,
            keys: [Some(init_keys), None, None],
            zero_rtt_keys,
            zero_rtt_sent: false,
            zero_rtt_accepted: false,
            zero_rtt_backup: BTreeMap::new(),
            app_secrets: None,
            prev_remote_app_key: None,
            key_phase: false,
            local_key_phase: false,
            crypto_recv: [RecvBuf::default(), RecvBuf::default(), RecvBuf::default()],
            crypto_send: [
                SendBuf::new(u64::MAX),
                SendBuf::new(u64::MAX),
                SendBuf::new(u64::MAX),
            ],
            streams: BTreeMap::new(),
            next_bidi_stream_id: 0,
            next_uni_stream_id: 2,
            peer_max_streams_bidi: init_peer_max_streams_bidi,
            peer_max_data: init_peer_max_data,
            sent_data_total: 0,
            local_max_data,
            local_recv_consumed: 0,
            local_recv_window: local_max_data,
            recovery: Recovery::default(),
            rr_stream_cursor: 0,
            pending_control: VecDeque::new(),
            pending_out: VecDeque::new(),
            handshake_complete: false,
            closed: false,
            close_reason: None,
            last_activity: now,
            debug,
        };
        // Pull initial ClientHello CRYPTO bytes from rustls.
        st.drain_tls_write();
        Ok(st)
    }

    pub fn new_server(
        tls_config: Arc<rustls::ServerConfig>,
        client_dcid: &[u8],
        client_scid: &[u8],
        now: Instant,
    ) -> Result<Self, QuicError> {
        let local_cid = random_cid(LOCAL_CID_LEN);
        let mut local_params = TransportParams::default();
        local_params.original_dest_cid = Some(client_dcid.to_vec());
        local_params.initial_source_cid = Some(local_cid.clone());
        let encoded_params = local_params.encode();

        let server_tls = ServerConnection::new(tls_config, Version::V1, encoded_params)
            .map_err(|e| QuicError::Tls(format!("rustls quic ServerConnection: {e}")))?;

        let init_keys = initial_keys(client_dcid, Side::Server);
        let local_max_data = local_params.initial_max_data;
        let debug = std::env::var_os("SLOP_DEBUG_H3").is_some();

        Ok(Self {
            side: Side::Server,
            tls: QuicTls::Server(server_tls),
            local_cid,
            remote_cid: client_scid.to_vec(),
            orig_dcid: client_dcid.to_vec(),
            retry_token: Vec::new(),
            retry_received: false,
            initial_crypto_backup: Vec::new(),
            local_params,
            peer_params: None,
            keys: [Some(init_keys), None, None],
            zero_rtt_keys: None,
            zero_rtt_sent: false,
            zero_rtt_accepted: false,
            zero_rtt_backup: BTreeMap::new(),
            app_secrets: None,
            prev_remote_app_key: None,
            key_phase: false,
            local_key_phase: false,
            crypto_recv: [RecvBuf::default(), RecvBuf::default(), RecvBuf::default()],
            crypto_send: [
                SendBuf::new(u64::MAX),
                SendBuf::new(u64::MAX),
                SendBuf::new(u64::MAX),
            ],
            streams: BTreeMap::new(),
            next_bidi_stream_id: 1,
            next_uni_stream_id: 3,
            peer_max_streams_bidi: 0,
            peer_max_data: 0,
            sent_data_total: 0,
            local_max_data,
            local_recv_consumed: 0,
            local_recv_window: local_max_data,
            recovery: Recovery::default(),
            rr_stream_cursor: 0,
            pending_control: VecDeque::new(),
            pending_out: VecDeque::new(),
            handshake_complete: false,
            closed: false,
            close_reason: None,
            last_activity: now,
            debug,
        })
    }

    pub fn negotiated_alpn(&self) -> Option<&[u8]> {
        match &self.tls {
            QuicTls::Client(c) => c.alpn_protocol(),
            QuicTls::Server(s) => s.alpn_protocol(),
        }
    }

    /// Effective 1-RTT UDP payload size negotiated with the peer (RFC 9000 §14).
    pub fn app_mtu(&self) -> usize {
        self.peer_params
            .as_ref()
            .map_or(MAX_UDP_PAYLOAD, |p| {
                (p.max_udp_payload_size as usize).clamp(MAX_UDP_PAYLOAD, APP_MAX_UDP_PAYLOAD)
            })
    }

    /// Effective idle timeout negotiated with the peer per RFC 9000 §10.1.
    pub fn effective_idle_timeout(&self) -> Duration {
        let local = self.local_params.max_idle_timeout;
        let peer = self.peer_params.as_ref().map_or(0, |p| p.max_idle_timeout);
        let ms = match (local, peer) {
            (0, 0) => 30_000,
            (l, 0) => l,
            (0, p) => p,
            (l, p) => l.min(p),
        };
        Duration::from_millis(ms.clamp(5_000, 60_000))
    }

    /// Check whether the peer's `MAX_STREAMS` limit currently allows opening a new bidi stream.
    pub fn can_open_bidi_stream(&self) -> bool {
        let opened = self.next_bidi_stream_id / 4;
        if self.peer_params.is_none() {
            opened < 100
        } else {
            opened < self.peer_max_streams_bidi
        }
    }

    /// Remove a finished stream from the stream table to reclaim memory on long-lived connections.
    pub fn remove_stream(&mut self, stream_id: u64) {
        self.streams.remove(&stream_id);
    }

    /// Open a new locally-initiated bidirectional stream (client: 0, 4, 8...; server: 1, 5, 9...).
    pub fn open_bidi_stream(&mut self) -> u64 {
        let id = self.next_bidi_stream_id;
        self.next_bidi_stream_id += 4;
        let peer_limit = self
            .peer_params
            .as_ref()
            .map_or(65536, |p| p.initial_max_stream_data_bidi_remote);
        let local_win = self.local_params.initial_max_stream_data_bidi_local;
        self.streams
            .insert(id, StreamState::new(id, peer_limit, local_win));
        id
    }

    /// Open a new locally-initiated unidirectional stream (client: 2, 6, 10...; server: 3, 7, 11...).
    pub fn open_uni_stream(&mut self) -> u64 {
        let id = self.next_uni_stream_id;
        self.next_uni_stream_id += 4;
        let peer_limit = self
            .peer_params
            .as_ref()
            .map_or(65536, |p| p.initial_max_stream_data_uni);
        self.streams.insert(id, StreamState::new(id, peer_limit, 0));
        id
    }

    fn ensure_remote_stream(&mut self, stream_id: u64) -> &mut StreamState {
        if !self.streams.contains_key(&stream_id) {
            let local_win = if is_bidi(stream_id) {
                self.local_params.initial_max_stream_data_bidi_remote
            } else {
                self.local_params.initial_max_stream_data_uni
            };
            let peer_win = if is_bidi(stream_id) {
                self.peer_params
                    .as_ref()
                    .map_or(65536, |p| p.initial_max_stream_data_bidi_local)
            } else {
                0
            };
            self.streams
                .insert(stream_id, StreamState::new(stream_id, peer_win, local_win));
        }
        self.streams.get_mut(&stream_id).unwrap()
    }

    pub fn stream_write(&mut self, stream_id: u64, data: &[u8], fin: bool) -> Result<(), QuicError> {
        let st = self
            .streams
            .get_mut(&stream_id)
            .ok_or_else(|| QuicError::Protocol(format!("unknown stream {stream_id}")))?;
        if !data.is_empty() {
            st.send.write(data);
        }
        if fin {
            st.send.finish();
        }
        // Keep a replay backup if we are writing before 1-RTT handshake finishes (for 0-RTT rejection recovery).
        if !self.handshake_complete && self.zero_rtt_keys.is_some() {
            let entry = self
                .zero_rtt_backup
                .entry(stream_id)
                .or_insert_with(|| (Vec::new(), false));
            entry.0.extend_from_slice(data);
            entry.1 |= fin;
        }
        Ok(())
    }

    pub fn stream_read(&mut self, stream_id: u64) -> Option<Vec<u8>> {
        let st = self.streams.get_mut(&stream_id)?;
        let data = st.recv.take_all();
        if data.is_empty() {
            return None;
        }
        let n = data.len() as u64;
        st.recv_consumed += n;
        if let Some(new_max) = st.maybe_advance_recv_window() {
            self.pending_control.push_back(Frame::MaxStreamData {
                stream_id,
                max_data: new_max,
            });
        }
        self.local_recv_consumed += n;
        let conn_target = self.local_recv_consumed + self.local_recv_window;
        if conn_target >= self.local_max_data + self.local_recv_window / 2 {
            self.local_max_data = conn_target;
            self.pending_control
                .push_back(Frame::MaxData(self.local_max_data));
        }
        Some(data)
    }

    pub fn stream_is_finished(&self, stream_id: u64) -> bool {
        self.streams
            .get(&stream_id)
            .map_or(false, |s| s.recv.is_finished() || s.reset_error.is_some())
    }

    /// Pull handshake CRYPTO bytes & key upgrades out of `rustls::quic::Connection`.
    fn drain_tls_write(&mut self) {
        loop {
            // Current write space: Initial until Handshake keys exist, then Handshake until 1-RTT.
            let write_space = if self.keys[PnSpace::AppData as usize].is_some() {
                PnSpace::AppData
            } else if self.keys[PnSpace::Handshake as usize].is_some() {
                PnSpace::Handshake
            } else {
                PnSpace::Initial
            };
            let mut buf = Vec::new();
            let kc = self.tls.write_hs(&mut buf);
            if !buf.is_empty() {
                if self.debug {
                    eprintln!(
                        "[h3] {:?} TLS write_hs {} bytes in {:?}",
                        self.side,
                        buf.len(),
                        write_space
                    );
                }
                if write_space == PnSpace::Initial && self.side == Side::Client {
                    self.initial_crypto_backup.extend_from_slice(&buf);
                }
                self.crypto_send[write_space as usize].write(&buf);
            }
            match kc {
                Some(KeyChange::Handshake { keys }) => {
                    if self.debug {
                        eprintln!("[h3] {:?} installed Handshake keys", self.side);
                    }
                    self.keys[PnSpace::Handshake as usize] = Some(keys);
                }
                Some(KeyChange::OneRtt { keys, next }) => {
                    if self.debug {
                        eprintln!("[h3] {:?} installed 1-RTT keys", self.side);
                    }
                    self.keys[PnSpace::AppData as usize] = Some(keys);
                    self.app_secrets = Some(next);
                }
                None => {
                    if buf.is_empty() {
                        break;
                    }
                }
            }
        }

        // Parse fresh peer transport parameters as soon as rustls receives them from the server.
        // Note: if we pre-seeded `peer_params` from a 0-RTT cache, always overwrite with the server's
        // live transport parameters once they arrive in EncryptedExtensions.
        if let Some(raw_tp) = self.tls.quic_transport_parameters() {
            if let Ok(tp) = TransportParams::decode(raw_tp) {
                let first_live = self.peer_params.is_none() || self.zero_rtt_keys.is_some();
                if first_live {
                    if self.debug {
                        eprintln!(
                            "[h3] {:?} peer transport params: max_data={}, bidi_local={}, bidi_remote={}, uni={}",
                            self.side,
                            tp.initial_max_data,
                            tp.initial_max_stream_data_bidi_local,
                            tp.initial_max_stream_data_bidi_remote,
                            tp.initial_max_stream_data_uni,
                        );
                    }
                    self.peer_max_data = tp.initial_max_data;
                    self.peer_max_streams_bidi =
                        self.peer_max_streams_bidi.max(tp.initial_max_streams_bidi);
                    self.recovery.max_ack_delay = Duration::from_millis(tp.max_ack_delay);
                    for (&sid, s) in &mut self.streams {
                        let peer_lim = if is_bidi(sid) {
                            if is_client_initiated(sid) == (self.side == Side::Client) {
                                tp.initial_max_stream_data_bidi_remote
                            } else {
                                tp.initial_max_stream_data_bidi_local
                            }
                        } else {
                            tp.initial_max_stream_data_uni
                        };
                        if peer_lim > s.send.max_data {
                            s.send.max_data = peer_lim;
                        }
                    }
                    self.peer_params = Some(tp);
                }
            }
        }

        // Mark handshake complete when rustls is no longer handshaking and 1-RTT keys are installed.
        let still_hs = match &self.tls {
            QuicTls::Client(c) => c.is_handshaking(),
            QuicTls::Server(s) => s.is_handshaking(),
        };
        if !self.handshake_complete && !still_hs && self.keys[PnSpace::AppData as usize].is_some() {
            self.handshake_complete = true;
            if self.side == Side::Client {
                let accepted = match &self.tls {
                    QuicTls::Client(c) => c.is_early_data_accepted(),
                    _ => false,
                };
                self.zero_rtt_accepted = accepted;
                let had_0rtt = self.zero_rtt_sent;
                self.zero_rtt_keys = None;
                if had_0rtt && !accepted {
                    // RFC 9001 §4.6.2: 0-RTT rejected — replay all 0-RTT stream bytes under 1-RTT!
                    if self.debug {
                        eprintln!("[h3] Client 0-RTT rejected by server; replaying streams over 1-RTT");
                    }
                    let backup = std::mem::take(&mut self.zero_rtt_backup);
                    // Clear unacked 0-RTT sent packets from AppData recovery state.
                    let in_flight_0rtt: usize = self
                        .recovery
                        .space(PnSpace::AppData)
                        .sent
                        .values()
                        .filter(|p| p.in_flight)
                        .map(|p| p.size)
                        .sum();
                    self.recovery.bytes_in_flight =
                        self.recovery.bytes_in_flight.saturating_sub(in_flight_0rtt);
                    let app = self.recovery.space_mut(PnSpace::AppData);
                    app.sent.clear();
                    app.ack_eliciting_in_flight = 0;
                    app.time_of_last_ack_eliciting = None;
                    app.loss_time = None;
                    self.sent_data_total = 0;
                    for (sid, (bytes, fin)) in backup {
                        if let Some(st) = self.streams.get_mut(&sid) {
                            let peer_lim = st.send.max_data;
                            st.send = SendBuf::new(peer_lim);
                            if !bytes.is_empty() {
                                st.send.write(&bytes);
                            }
                            if fin {
                                st.send.finish();
                            }
                        }
                    }
                } else {
                    self.zero_rtt_backup.clear();
                    if had_0rtt && self.debug {
                        eprintln!("[h3] Client 0-RTT ACCEPTED by server!");
                    }
                }
            }
            if self.side == Side::Server {
                self.recovery.handshake_confirmed = true;
                self.pending_control.push_back(Frame::HandshakeDone);
            }
            if self.debug {
                eprintln!(
                    "[h3] {:?} handshake complete! ALPN={:?} (0-RTT={})",
                    self.side,
                    self.negotiated_alpn()
                        .map(|a| String::from_utf8_lossy(a).into_owned()),
                    self.zero_rtt_accepted
                );
            }
        }
    }

    /// Process an incoming UDP datagram.
    pub fn on_datagram(&mut self, datagram: &[u8], now: Instant) -> Result<(), QuicError> {
        if self.closed {
            return Ok(());
        }
        self.last_activity = now;
        let parts = split_datagram(datagram, self.local_cid.len());
        for part in parts {
            let raw = match part {
                Ok(r) => r,
                Err(_) => continue, // Ignore malformed/unrecognized coalesced tail.
            };
            match raw {
                RawPacket::VersionNegotiation { versions, .. } => {
                    if !versions.contains(&crate::packet::QUIC_VERSION_1) {
                        self.closed = true;
                        return Err(QuicError::Protocol("server does not support QUIC v1".into()));
                    }
                }
                RawPacket::Retry {
                    scid, token, ..
                } => {
                    if self.side == Side::Client && !self.retry_received && !token.is_empty() {
                        if self.debug {
                            eprintln!(
                                "[h3] Client received Retry (new scid={} bytes, token={} bytes)",
                                scid.len(),
                                token.len()
                            );
                        }
                        self.retry_received = true;
                        self.zero_rtt_keys = None; // Replay any 0-RTT streams over 1-RTT after Retry.
                        self.remote_cid = scid.to_vec();
                        self.retry_token = token.to_vec();
                        // Re-derive Initial keys using the Retry SCID (RFC 9001 §5.2).
                        self.keys[PnSpace::Initial as usize] =
                            Some(initial_keys(&self.remote_cid, Side::Client));
                        // Reset Initial space and resend ClientHello with the Retry token.
                        self.recovery.discard_space(PnSpace::Initial);
                        self.recovery.spaces[PnSpace::Initial as usize] = Default::default();
                        self.crypto_send[PnSpace::Initial as usize] = SendBuf::new(u64::MAX);
                        let ch = self.initial_crypto_backup.clone();
                        self.crypto_send[PnSpace::Initial as usize].write(&ch);
                    }
                }
                RawPacket::Protected { space, .. } => {
                    let largest_pn = self.recovery.space(space).largest_recv;
                    let dec = {
                        let Some(ref ks) = self.keys[space as usize] else {
                            continue; // Keys for this space not yet available; drop & peer will retransmit.
                        };
                        match decrypt_packet(&raw, &ks.remote, largest_pn) {
                            Ok(d) => d,
                            Err(_) => {
                                // Check for 1-RTT Key Phase rotation (RFC 9001 §6).
                                if space == PnSpace::AppData {
                                    if let Some(d) = self.try_key_update_decrypt(&raw, largest_pn) {
                                        d
                                    } else {
                                        continue;
                                    }
                                } else {
                                    continue;
                                }
                            }
                        }
                    };

                    // On first Initial/Handshake packet from server, adopt server's SCID as our DCID (RFC 9000 §7.2).
                    if self.side == Side::Client
                        && dec.ty == PacketType::Initial
                        && self.recovery.space(PnSpace::Initial).largest_recv.is_none()
                        && !dec.scid.is_empty()
                    {
                        self.remote_cid = dec.scid.clone();
                    }

                    let frames = Frame::decode_all(&dec.payload)?;
                    let ack_eliciting = frames.iter().any(|f| f.is_ack_eliciting());
                    let immediate_ack = space != PnSpace::AppData;
                    let is_new = self.recovery.space_mut(space).on_packet_received(
                        dec.pn,
                        ack_eliciting,
                        immediate_ack,
                        now,
                    );
                    if !is_new {
                        continue; // Duplicate packet
                    }

                    for frame in frames {
                        self.handle_frame(space, frame, now)?;
                    }

                    // Discard Initial space once Handshake packets are processed on client.
                    if self.side == Side::Client
                        && space == PnSpace::Handshake
                        && self.keys[PnSpace::Handshake as usize].is_some()
                        && !self.recovery.space(PnSpace::Initial).discarded
                    {
                        self.recovery.discard_space(PnSpace::Initial);
                        self.keys[PnSpace::Initial as usize] = None;
                    }
                }
            }
        }
        Ok(())
    }

    fn try_key_update_decrypt(
        &mut self,
        raw: &RawPacket<'_>,
        largest_pn: Option<u64>,
    ) -> Option<crate::packet::DecryptedPacket> {
        let secrets = self.app_secrets.as_mut()?;
        let next_set: PacketKeySet = secrets.next_packet_keys();
        let cur_hp = self.keys[PnSpace::AppData as usize].as_ref()?;
        // Try decrypting with the rotated remote packet key and existing header protection key.
        let RawPacket::Protected {
            ty,
            space,
            dcid,
            scid,
            token,
            pn_offset,
            raw: bytes,
        } = *raw
        else {
            return None;
        };
        let sample_len = cur_hp.remote.header.sample_len();
        let sample_offset = pn_offset + 4;
        if bytes.len() < sample_offset + sample_len {
            return None;
        }
        let mut buf = bytes.to_vec();
        let sample = bytes[sample_offset..sample_offset + sample_len].to_vec();
        let mut first = buf[0];
        let mut pnb = [buf[pn_offset], buf[pn_offset + 1], buf[pn_offset + 2], buf[pn_offset + 3]];
        cur_hp.remote.header.decrypt_in_place(&sample, &mut first, &mut pnb).ok()?;
        let pn_len = ((first & 0x03) as usize) + 1;
        let key_phase = (first & 0x04) != 0;
        buf[0] = first;
        buf[pn_offset..pn_offset + pn_len].copy_from_slice(&pnb[..pn_len]);
        let mut trunc_pn = 0u64;
        for &b in &buf[pn_offset..pn_offset + pn_len] {
            trunc_pn = (trunc_pn << 8) | (b as u64);
        }
        let pn = crate::packet::decode_pn(largest_pn, trunc_pn, pn_len * 8);
        let header_len = pn_offset + pn_len;
        let (header, payload_and_tag) = buf.split_at_mut(header_len);
        let plain = next_set.remote.decrypt_in_place(pn, header, payload_and_tag).ok()?;
        let payload = plain.to_vec();

        // Install rotated keys permanently!
        if let Some(ref mut ks) = self.keys[PnSpace::AppData as usize] {
            let old_remote = std::mem::replace(&mut ks.remote.packet, next_set.remote);
            self.prev_remote_app_key = Some(old_remote);
            ks.local.packet = next_set.local;
            self.key_phase = key_phase;
            self.local_key_phase = key_phase;
        }
        Some(crate::packet::DecryptedPacket {
            ty,
            space,
            dcid: dcid.to_vec(),
            scid: scid.to_vec(),
            token: token.to_vec(),
            pn,
            key_phase,
            payload,
        })
    }

    fn handle_frame(&mut self, space: PnSpace, frame: Frame, now: Instant) -> Result<(), QuicError> {
        match frame {
            Frame::Padding(_) | Frame::Ping => {}
            Frame::Ack {
                largest,
                delay,
                ranges,
                ..
            } => {
                let exp = self
                    .peer_params
                    .as_ref()
                    .map_or(3, |p| p.ack_delay_exponent)
                    .min(20);
                let ack_delay = Duration::from_micros(delay.saturating_mul(1u64 << (exp as u32)));
                let lost = self
                    .recovery
                    .on_ack_received(space, largest, ack_delay, &ranges, now);
                self.requeue_lost(space, lost);
            }
            Frame::Crypto { offset, data } => {
                self.crypto_recv[space as usize].push(offset, &data, false)?;
                let contiguous = self.crypto_recv[space as usize].take_all();
                if !contiguous.is_empty() {
                    if self.debug {
                        eprintln!(
                            "[h3] {:?} TLS read_hs {} bytes in {:?}",
                            self.side,
                            contiguous.len(),
                            space
                        );
                    }
                    let tls_space = match space {
                        PnSpace::Initial => TlsSpace::Initial,
                        PnSpace::Handshake => TlsSpace::Handshake,
                        PnSpace::AppData => TlsSpace::ApplicationData,
                    };
                    self.tls
                        .read_hs_in_space(&contiguous, tls_space)
                        .map_err(|e| QuicError::Tls(format!("TLS handshake error: {e}")))?;
                    self.drain_tls_write();
                }
            }
            Frame::Stream {
                stream_id,
                offset,
                fin,
                data,
            } => {
                let st = self.ensure_remote_stream(stream_id);
                st.recv.push(offset, &data, fin)?;
            }
            Frame::ResetStream {
                stream_id,
                error_code,
                ..
            } => {
                let st = self.ensure_remote_stream(stream_id);
                st.reset_error = Some(error_code);
            }
            Frame::StopSending {
                stream_id,
                error_code,
            } => {
                let st = self.ensure_remote_stream(stream_id);
                st.stop_sending_error = Some(error_code);
                st.send.data.clear();
                st.send.retransmit.clear();
                st.send.fin_sent = true;
            }
            Frame::MaxData(max) => {
                if max > self.peer_max_data {
                    self.peer_max_data = max;
                }
            }
            Frame::MaxStreamData {
                stream_id,
                max_data,
            } => {
                if let Some(st) = self.streams.get_mut(&stream_id) {
                    if max_data > st.send.max_data {
                        st.send.max_data = max_data;
                    }
                }
            }
            Frame::MaxStreams { bidi, max_streams } => {
                if bidi && max_streams > self.peer_max_streams_bidi {
                    self.peer_max_streams_bidi = max_streams;
                }
            }
            Frame::DataBlocked(_) => {
                let conn_target = self.local_recv_consumed + self.local_recv_window;
                if conn_target > self.local_max_data {
                    self.local_max_data = conn_target;
                }
                self.pending_control
                    .push_back(Frame::MaxData(self.local_max_data));
            }
            Frame::StreamDataBlocked { stream_id, .. } => {
                if let Some(st) = self.streams.get_mut(&stream_id) {
                    let target = st.recv_consumed + st.recv_window_size;
                    if target > st.recv_max_data {
                        st.recv_max_data = target;
                    }
                    self.pending_control.push_back(Frame::MaxStreamData {
                        stream_id,
                        max_data: st.recv_max_data,
                    });
                }
            }
            Frame::StreamsBlocked { .. }
            | Frame::NewToken { .. }
            | Frame::NewConnectionId { .. }
            | Frame::RetireConnectionId(_)
            | Frame::PathResponse(_)
            | Frame::Datagram(_) => {}
            Frame::PathChallenge(data) => {
                self.pending_control.push_back(Frame::PathResponse(data));
            }
            Frame::HandshakeDone => {
                self.recovery.handshake_confirmed = true;
                self.recovery.discard_space(PnSpace::Handshake);
                self.keys[PnSpace::Handshake as usize] = None;
            }
            Frame::ConnectionClose {
                app,
                error_code,
                reason,
                ..
            } => {
                let msg = String::from_utf8_lossy(&reason).into_owned();
                if self.debug {
                    eprintln!(
                        "[h3] {:?} peer CONNECTION_CLOSE (app={app}, code=0x{error_code:x}): {msg}",
                        self.side
                    );
                }
                self.closed = true;
                self.close_reason = Some(format!(
                    "peer closed (app={app}, code=0x{error_code:x}): {msg}"
                ));
            }
        }
        Ok(())
    }

    fn requeue_lost(&mut self, space: PnSpace, items: Vec<RetransmitItem>) {
        for item in items {
            match item {
                RetransmitItem::Crypto { offset, data } => {
                    if !self.recovery.space(space).discarded {
                        self.crypto_send[space as usize].queue_retransmit(offset, data, false);
                    }
                }
                RetransmitItem::Stream {
                    stream_id,
                    offset,
                    fin,
                    data,
                } => {
                    if let Some(st) = self.streams.get_mut(&stream_id) {
                        st.send.queue_retransmit(offset, data, fin);
                    }
                }
                RetransmitItem::MaxData(m) => {
                    self.pending_control.push_back(Frame::MaxData(m.max(self.local_max_data)));
                }
                RetransmitItem::MaxStreamData {
                    stream_id,
                    max_data,
                } => {
                    self.pending_control.push_back(Frame::MaxStreamData {
                        stream_id,
                        max_data,
                    });
                }
                RetransmitItem::MaxStreams { bidi, max_streams } => {
                    self.pending_control.push_back(Frame::MaxStreams { bidi, max_streams });
                }
                RetransmitItem::ResetStream {
                    stream_id,
                    error_code,
                    final_size,
                } => {
                    self.pending_control.push_back(Frame::ResetStream {
                        stream_id,
                        error_code,
                        final_size,
                    });
                }
                RetransmitItem::StopSending {
                    stream_id,
                    error_code,
                } => {
                    self.pending_control.push_back(Frame::StopSending {
                        stream_id,
                        error_code,
                    });
                }
            }
        }
    }

    /// Handle expired loss-detection or PTO timers.
    pub fn on_timeout(&mut self, now: Instant) {
        if self.closed {
            return;
        }
        if let Some((deadline, space, is_pto)) = self.recovery.next_timer() {
            if now < deadline {
                return;
            }
            if !is_pto {
                let lost = self.recovery.detect_lost_packets(space, now);
                self.requeue_lost(space, lost);
            } else {
                self.recovery.pto_count += 1;
                if self.debug {
                    eprintln!(
                        "[h3] {:?} PTO #{} fired in {:?}",
                        self.side, self.recovery.pto_count, space
                    );
                }
                // Re-queue oldest unacked items in this space, or send a PING probe.
                let mut probed = false;
                if let Some(oldest) = self.recovery.space(space).sent.values().next().cloned() {
                    if !oldest.items.is_empty() {
                        self.requeue_lost(space, oldest.items);
                        probed = true;
                    }
                }
                if !probed {
                    if space == PnSpace::AppData {
                        self.pending_control.push_back(Frame::Ping);
                    } else {
                        // Force an ACK+PING packet in Initial/Handshake space.
                        let _ = self.build_probe_packet(space, now);
                    }
                }
            }
        }
    }

    fn build_probe_packet(&mut self, space: PnSpace, now: Instant) -> Result<(), QuicError> {
        let Some(ref ks) = self.keys[space as usize] else {
            return Ok(());
        };
        let mut plain = Vec::new();
        Frame::Ping.encode(&mut plain);
        let pn = self.recovery.space_mut(space).alloc_pn();
        let largest_acked = self.recovery.space(space).largest_acked;
        let pkt = match space {
            PnSpace::Initial => encrypt_long_packet(
                PacketType::Initial,
                &self.remote_cid,
                &self.local_cid,
                &self.retry_token,
                pn,
                largest_acked,
                &plain,
                &ks.local,
                if self.side == Side::Client { MIN_INITIAL_DATAGRAM } else { 0 },
            )?,
            PnSpace::Handshake => encrypt_long_packet(
                PacketType::Handshake,
                &self.remote_cid,
                &self.local_cid,
                &[],
                pn,
                largest_acked,
                &plain,
                &ks.local,
                0,
            )?,
            PnSpace::AppData => encrypt_short_packet(
                &self.remote_cid,
                pn,
                largest_acked,
                self.local_key_phase,
                &plain,
                &ks.local,
            )?,
        };
        let sz = pkt.len();
        self.recovery
            .on_packet_sent(space, pn, sz, true, true, Vec::new(), now);
        self.pending_out.push_back(pkt);
        Ok(())
    }

    /// Generate all ready outgoing UDP datagrams (coalescing Initial + Handshake where possible).
    pub fn poll_transmit(&mut self, now: Instant) -> Result<Vec<Vec<u8>>, QuicError> {
        let mut out: Vec<Vec<u8>> = self.pending_out.drain(..).collect();
        if self.closed {
            return Ok(out);
        }

        // 1. Initial & Handshake packets (coalesced into one datagram when they fit).
        let mut coalesced = Vec::new();
        let mut has_client_initial = false;
        for space in [PnSpace::Initial, PnSpace::Handshake] {
            if self.recovery.space(space).discarded || self.keys[space as usize].is_none() {
                continue;
            }
            loop {
                let ack_needed = self.recovery.space(space).ack_needed;
                let has_crypto = self.crypto_send[space as usize].has_pending();
                if !ack_needed && !has_crypto {
                    break;
                }
                let mut plain = Vec::new();
                let mut items = Vec::new();
                let mut ack_eliciting = false;

                if ack_needed {
                    let exp = self.local_params.ack_delay_exponent;
                    if let Some(ack) = self.recovery.space_mut(space).build_ack(now, exp) {
                        ack.encode(&mut plain);
                    }
                }
                let max_crypto = MAX_UDP_PAYLOAD.saturating_sub(plain.len() + 80);
                if max_crypto > 0 {
                    if let Some((off, chunk, _, _)) =
                        self.crypto_send[space as usize].next_chunk(max_crypto, u64::MAX)
                    {
                        Frame::Crypto {
                            offset: off,
                            data: chunk.clone(),
                        }
                        .encode(&mut plain);
                        items.push(RetransmitItem::Crypto {
                            offset: off,
                            data: chunk,
                        });
                        ack_eliciting = true;
                    }
                }
                if plain.is_empty() {
                    break;
                }

                let pn = self.recovery.space_mut(space).alloc_pn();
                let largest_acked = self.recovery.space(space).largest_acked;
                let ty = if space == PnSpace::Initial {
                    PacketType::Initial
                } else {
                    PacketType::Handshake
                };
                let ks = self.keys[space as usize].as_ref().unwrap();
                let pad = if space == PnSpace::Initial && self.side == Side::Client {
                    MIN_INITIAL_DATAGRAM
                } else {
                    0
                };
                let pkt = encrypt_long_packet(
                    ty,
                    &self.remote_cid,
                    &self.local_cid,
                    if space == PnSpace::Initial {
                        &self.retry_token
                    } else {
                        &[]
                    },
                    pn,
                    largest_acked,
                    &plain,
                    &ks.local,
                    pad,
                )?;

                if space == PnSpace::Initial && self.side == Side::Client {
                    has_client_initial = true;
                }

                let sz = pkt.len();
                self.recovery
                    .on_packet_sent(space, pn, sz, ack_eliciting, ack_eliciting, items, now);

                if !coalesced.is_empty() && coalesced.len() + pkt.len() > MAX_UDP_PAYLOAD {
                    if has_client_initial && coalesced.len() < MIN_INITIAL_DATAGRAM {
                        coalesced.resize(MIN_INITIAL_DATAGRAM, 0);
                    }
                    out.push(std::mem::take(&mut coalesced));
                    has_client_initial = space == PnSpace::Initial && self.side == Side::Client;
                }
                coalesced.extend_from_slice(&pkt);
            }
        }
        if !coalesced.is_empty() {
            if has_client_initial && coalesced.len() < MIN_INITIAL_DATAGRAM {
                // RFC 9000 §14.1: pad datagrams carrying client Initial packets to >= 1200 bytes.
                // Re-pad by appending trailing zeros only if NOT followed by Short header —
                // actually RFC 9000 §14.1 says padding MUST be inside an Initial packet or
                // trailing bytes inside an Initial packet! So let's pad inside the Initial packet
                // directly whenever coalesced.len() < 1200 and only Initial is present!
                // Wait: if `coalesced` contains an Initial packet followed by Handshake,
                // trailing zeros after Handshake fail Short-header parsing unless ignored,
                // OR we pad the Initial packet itself to MIN_INITIAL_DATAGRAM when sent alone.
                // Let's handle the Initial padding cleanly below by re-encrypting? No, simpler:
                // pad client Initial packets directly when `pad_to_min_len = MIN_INITIAL_DATAGRAM`!
                coalesced.resize(MIN_INITIAL_DATAGRAM, 0);
            }
            out.push(coalesced);
        }

        // 1b. 0-RTT Early Data packets (RFC 9001 §4.6) before 1-RTT keys are installed.
        if self.keys[PnSpace::AppData as usize].is_none() && self.zero_rtt_keys.is_some() {
            let mut sent_0rtt = 0usize;
            while sent_0rtt < 8 {
                let has_stream = self.streams.values().any(|s| s.send.has_pending());
                if !has_stream || !self.recovery.can_send(MAX_UDP_PAYLOAD) {
                    break;
                }
                let mut plain = Vec::new();
                let mut items = Vec::new();
                let max_payload = MAX_UDP_PAYLOAD
                    .saturating_sub(1 + 4 + 1 + self.remote_cid.len() + 1 + self.local_cid.len() + 2 + 4 + AEAD_TAG_LEN);
                let stream_ids: Vec<u64> = self
                    .streams
                    .iter()
                    .filter(|(_, s)| s.send.has_pending())
                    .map(|(&id, _)| id)
                    .collect();
                for sid in stream_ids {
                    let header_budget = 24;
                    if plain.len() + header_budget >= max_payload {
                        break;
                    }
                    let room = max_payload - plain.len() - header_budget;
                    let conn_avail = self.peer_max_data.saturating_sub(self.sent_data_total);
                    let chunk = self
                        .streams
                        .get_mut(&sid)
                        .and_then(|s| s.send.next_chunk(room, conn_avail));
                    if let Some((off, data, fin, consumed)) = chunk {
                        self.sent_data_total += consumed;
                        Frame::Stream {
                            stream_id: sid,
                            offset: off,
                            fin,
                            data: data.clone(),
                        }
                        .encode(&mut plain);
                        items.push(RetransmitItem::Stream {
                            stream_id: sid,
                            offset: off,
                            fin,
                            data,
                        });
                    }
                }
                if plain.is_empty() {
                    break;
                }
                let pn = self.recovery.space_mut(PnSpace::AppData).alloc_pn();
                let largest_acked = self.recovery.space(PnSpace::AppData).largest_acked;
                let zkeys = self.zero_rtt_keys.as_ref().unwrap();
                let pkt = encrypt_long_packet(
                    PacketType::ZeroRtt,
                    &self.remote_cid,
                    &self.local_cid,
                    &[],
                    pn,
                    largest_acked,
                    &plain,
                    zkeys,
                    0,
                )?;
                let sz = pkt.len();
                self.recovery
                    .on_packet_sent(PnSpace::AppData, pn, sz, true, true, items, now);
                self.zero_rtt_sent = true;
                out.push(pkt);
                sent_0rtt += 1;
            }
        }

        // 2. 1-RTT ApplicationData packets (subject to congestion window).
        if self.keys[PnSpace::AppData as usize].is_some() {
            let mtu = self.app_mtu();
            let mut sent_packets = 0usize;
            while sent_packets < 64 {
                let has_crypto = self.crypto_send[PnSpace::AppData as usize].has_pending();
                let has_ctrl = !self.pending_control.is_empty();
                let has_stream = self.streams.values().any(|s| s.send.has_pending());
                let cwnd_ok = self.recovery.can_send(mtu) || self.recovery.bytes_in_flight == 0;
                let sending_data = has_ctrl || has_crypto || (cwnd_ok && has_stream);
                let ack_needed = self
                    .recovery
                    .space(PnSpace::AppData)
                    .should_send_ack(now, sending_data);
                if !ack_needed && !sending_data {
                    break;
                }

                let mut plain = Vec::new();
                let mut items = Vec::new();
                let mut ack_eliciting = false;
                let max_payload = mtu - 1 - self.remote_cid.len() - 4 - AEAD_TAG_LEN;

                if ack_needed {
                    let exp = self.local_params.ack_delay_exponent;
                    if let Some(ack) = self.recovery.space_mut(PnSpace::AppData).build_ack(now, exp) {
                        ack.encode(&mut plain);
                    }
                }

                while let Some(ctrl) = self.pending_control.front() {
                    let mut tmp = Vec::new();
                    ctrl.encode(&mut tmp);
                    if plain.len() + tmp.len() > max_payload {
                        break;
                    }
                    let ctrl = self.pending_control.pop_front().unwrap();
                    if ctrl.is_ack_eliciting() {
                        ack_eliciting = true;
                    }
                    match &ctrl {
                        Frame::MaxData(m) => items.push(RetransmitItem::MaxData(*m)),
                        Frame::MaxStreamData {
                            stream_id,
                            max_data,
                        } => items.push(RetransmitItem::MaxStreamData {
                            stream_id: *stream_id,
                            max_data: *max_data,
                        }),
                        Frame::MaxStreams { bidi, max_streams } => {
                            items.push(RetransmitItem::MaxStreams {
                                bidi: *bidi,
                                max_streams: *max_streams,
                            })
                        }
                        Frame::ResetStream {
                            stream_id,
                            error_code,
                            final_size,
                        } => items.push(RetransmitItem::ResetStream {
                            stream_id: *stream_id,
                            error_code: *error_code,
                            final_size: *final_size,
                        }),
                        Frame::StopSending {
                            stream_id,
                            error_code,
                        } => items.push(RetransmitItem::StopSending {
                            stream_id: *stream_id,
                            error_code: *error_code,
                        }),
                        _ => {}
                    }
                    plain.extend_from_slice(&tmp);
                }

                if has_crypto && plain.len() + 32 < max_payload {
                    let room = max_payload - plain.len() - 16;
                    if let Some((off, chunk, _, _)) =
                        self.crypto_send[PnSpace::AppData as usize].next_chunk(room, u64::MAX)
                    {
                        Frame::Crypto {
                            offset: off,
                            data: chunk.clone(),
                        }
                        .encode(&mut plain);
                        items.push(RetransmitItem::Crypto {
                            offset: off,
                            data: chunk,
                        });
                        ack_eliciting = true;
                    }
                }

                if cwnd_ok && has_stream {
                    // Round-robin over streams with pending data so one large upload
                    // never starves concurrent GET/control streams.
                    let mut stream_ids: Vec<u64> = self
                        .streams
                        .iter()
                        .filter(|(_, s)| s.send.has_pending())
                        .map(|(&id, _)| id)
                        .collect();
                    if let Some(pos) = stream_ids.iter().position(|&id| id > self.rr_stream_cursor) {
                        stream_ids.rotate_left(pos);
                    }
                    let mut last_sent_sid = None;
                    for sid in stream_ids {
                        let header_budget = 24;
                        if plain.len() + header_budget >= max_payload {
                            break;
                        }
                        let room = max_payload - plain.len() - header_budget;
                        let conn_avail = self.peer_max_data.saturating_sub(self.sent_data_total);
                        let chunk = self
                            .streams
                            .get_mut(&sid)
                            .and_then(|s| s.send.next_chunk(room, conn_avail));
                        if let Some((off, data, fin, consumed)) = chunk {
                            self.sent_data_total += consumed;
                            Frame::Stream {
                                stream_id: sid,
                                offset: off,
                                fin,
                                data: data.clone(),
                            }
                            .encode(&mut plain);
                            items.push(RetransmitItem::Stream {
                                stream_id: sid,
                                offset: off,
                                fin,
                                data,
                            });
                            ack_eliciting = true;
                            last_sent_sid = Some(sid);
                        }
                    }
                    if let Some(sid) = last_sent_sid {
                        self.rr_stream_cursor = sid;
                    }
                }

                if plain.is_empty() {
                    break;
                }

                let pn = self.recovery.space_mut(PnSpace::AppData).alloc_pn();
                let largest_acked = self.recovery.space(PnSpace::AppData).largest_acked;
                let ks = self.keys[PnSpace::AppData as usize].as_ref().unwrap();
                let pkt = encrypt_short_packet(
                    &self.remote_cid,
                    pn,
                    largest_acked,
                    self.local_key_phase,
                    &plain,
                    &ks.local,
                )?;
                let sz = pkt.len();
                self.recovery
                    .on_packet_sent(PnSpace::AppData, pn, sz, ack_eliciting, ack_eliciting, items, now);
                out.push(pkt);
                sent_packets += 1;
            }
        }

        // Fixup RFC 9000 §14.1: if we emitted a client Initial packet that is shorter than 1200
        // bytes, re-check — note we already resized `coalesced` to 1200 above, wait: for strict
        // servers (like Cloudflare/Google), padding MUST be encrypted PADDING frames INSIDE the
        // Initial packet (not trailing plaintext zeros outside the packet)! Let's make sure the
        // Initial packet itself is padded to `MIN_INITIAL_DATAGRAM` whenever `space == Initial &&
        // side == Client`. (Handled in the loop? Let's pad `Initial` right inside `encrypt_long_packet`!)
        Ok(out)
    }

    /// Build a `CONNECTION_CLOSE` packet for graceful teardown.
    pub fn close_packet(&mut self, app: bool, error_code: u64, reason: &str) -> Option<Vec<u8>> {
        self.closed = true;
        let mut plain = Vec::new();
        Frame::ConnectionClose {
            app,
            error_code,
            frame_type: 0,
            reason: reason.as_bytes().to_vec(),
        }
        .encode(&mut plain);
        if let Some(ref ks) = self.keys[PnSpace::AppData as usize] {
            let pn = self.recovery.space_mut(PnSpace::AppData).alloc_pn();
            let largest_acked = self.recovery.space(PnSpace::AppData).largest_acked;
            return encrypt_short_packet(
                &self.remote_cid,
                pn,
                largest_acked,
                self.local_key_phase,
                &plain,
                &ks.local,
            )
            .ok();
        }
        if let Some(ref ks) = self.keys[PnSpace::Initial as usize] {
            let pn = self.recovery.space_mut(PnSpace::Initial).alloc_pn();
            let largest_acked = self.recovery.space(PnSpace::Initial).largest_acked;
            return encrypt_long_packet(
                PacketType::Initial,
                &self.remote_cid,
                &self.local_cid,
                &self.retry_token,
                pn,
                largest_acked,
                &plain,
                &ks.local,
                0,
            )
            .ok();
        }
        None
    }
}

/// Thread-safe handle that wakes a blocked [`QuicConn`] UDP `recv_from` immediately via loopback.
pub struct WakeHandle {
    wake_sock: UdpSocket,
    target: SocketAddr,
}

impl WakeHandle {
    pub fn wake(&self) {
        let _ = self.wake_sock.send_to(&[0u8], self.target);
    }
}

/// UDP-backed QUIC v1 client connection.
pub struct QuicConn {
    pub socket: UdpSocket,
    pub peer: SocketAddr,
    pub state: QuicState,
    recv_buf: Vec<u8>,
}

impl QuicConn {
    /// Connect to `peer` with SNI `server_name` and ALPN `alpn`, completing the QUIC+TLS handshake.
    pub fn connect(
        peer: SocketAddr,
        server_name: &str,
        alpn: &[&[u8]],
        tls_config: Arc<rustls::ClientConfig>,
        timeout: Duration,
    ) -> Result<Self, QuicError> {
        Self::connect_with_0rtt(peer, server_name, alpn, tls_config, None, timeout, |_| Ok(()))
    }

    /// Connect with optional remembered peer transport parameters for QUIC 0-RTT early data.
    /// `on_early_data` is called before sending Flight 1 if `zero_rtt_keys` are available so the
    /// caller (e.g. HTTP/3) can queue control/preface streams into the 0-RTT flight.
    pub fn connect_with_0rtt<F>(
        peer: SocketAddr,
        server_name: &str,
        alpn: &[&[u8]],
        tls_config: Arc<rustls::ClientConfig>,
        remembered_peer_params: Option<TransportParams>,
        timeout: Duration,
        on_early_data: F,
    ) -> Result<Self, QuicError>
    where
        F: FnOnce(&mut QuicState) -> Result<(), QuicError>,
    {
        let bind_addr: SocketAddr = if peer.is_ipv6() {
            "[::]:0".parse().unwrap()
        } else {
            "0.0.0.0:0".parse().unwrap()
        };
        let socket = UdpSocket::bind(bind_addr).map_err(QuicError::Io)?;

        let now = Instant::now();
        let mut state = QuicState::new_client_with_0rtt(
            tls_config,
            server_name,
            alpn,
            remembered_peer_params,
            now,
        )?;
        if state.zero_rtt_keys.is_some() {
            on_early_data(&mut state)?;
        }
        let mut conn = Self {
            socket,
            peer,
            state,
            recv_buf: vec![0u8; 65536],
        };

        // Drive handshake until complete or timeout.
        let deadline = Instant::now() + timeout;
        conn.flush()?;
        while !conn.state.handshake_complete {
            if conn.state.closed {
                return Err(QuicError::Protocol(
                    conn.state
                        .close_reason
                        .clone()
                        .unwrap_or_else(|| "connection closed during handshake".into()),
                ));
            }
            if Instant::now() >= deadline {
                return Err(QuicError::Timeout);
            }
            conn.step(deadline)?;
        }
        // Flush any 1-RTT packets (e.g. Handshake Finished + 0-RTT rejection replay if any).
        conn.flush()?;
        Ok(conn)
    }

    /// Create a [`WakeHandle`] that can interrupt [`QuicConn::step_with_max_wait`] from another thread.
    pub fn wake_handle(&self) -> Result<WakeHandle, QuicError> {
        let local = self.socket.local_addr().map_err(QuicError::Io)?;
        let (bind_addr, target_ip): (&str, IpAddr) = if self.peer.is_ipv6() {
            ("[::1]:0", IpAddr::V6(Ipv6Addr::LOCALHOST))
        } else {
            ("127.0.0.1:0", IpAddr::V4(Ipv4Addr::LOCALHOST))
        };
        let wake_sock = UdpSocket::bind(bind_addr).map_err(QuicError::Io)?;
        let target = SocketAddr::new(target_ip, local.port());
        Ok(WakeHandle { wake_sock, target })
    }

    /// Flush all pending outgoing QUIC packets to the UDP socket.
    pub fn flush(&mut self) -> Result<(), QuicError> {
        let now = Instant::now();
        let pkts = self.state.poll_transmit(now)?;
        for pkt in pkts {
            self.socket.send_to(&pkt, self.peer).map_err(QuicError::Io)?;
        }
        Ok(())
    }

    /// Wait for one incoming UDP datagram (or next recovery/overall deadline), process it, and flush.
    pub fn step(&mut self, deadline: Instant) -> Result<(), QuicError> {
        self.step_with_max_wait(deadline, Duration::from_millis(50))
    }

    /// Like [`QuicConn::step`], with a configurable upper bound on blocking wait time.
    pub fn step_with_max_wait(
        &mut self,
        deadline: Instant,
        max_wait: Duration,
    ) -> Result<(), QuicError> {
        let now = Instant::now();
        let timer_deadline = self
            .state
            .recovery
            .next_timer()
            .map(|(t, _, _)| t)
            .unwrap_or(deadline);
        let ack_deadline = self
            .state
            .recovery
            .next_ack_deadline()
            .unwrap_or(deadline);
        let wait_until = timer_deadline.min(ack_deadline).min(deadline);
        let wait = wait_until
            .saturating_duration_since(now)
            .max(Duration::from_millis(1))
            .min(max_wait);
        self.socket
            .set_read_timeout(Some(wait))
            .map_err(QuicError::Io)?;

        match self.socket.recv_from(&mut self.recv_buf) {
            Ok((n, src)) => {
                if n > 0 && src == self.peer {
                    self.state.on_datagram(&self.recv_buf[..n], Instant::now())?;
                }
                // Drain any additional queued datagrams non-blockingly so we batch ACKs cleanly
                // and also pick up peer packets queued behind a loopback wake packet.
                let _ = self.socket.set_nonblocking(true);
                for _ in 0..128 {
                    match self.socket.recv_from(&mut self.recv_buf) {
                        Ok((m, src2)) => {
                            if m > 0 && src2 == self.peer {
                                self.state.on_datagram(&self.recv_buf[..m], Instant::now())?;
                            }
                        }
                        _ => break,
                    }
                }
                let _ = self.socket.set_nonblocking(false);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                self.state.on_timeout(Instant::now());
            }
            Err(e) => return Err(QuicError::Io(e)),
        }
        self.flush()?;
        Ok(())
    }

    pub fn close(&mut self, app: bool, error_code: u64, reason: &str) {
        if let Some(pkt) = self.state.close_packet(app, error_code, reason) {
            let _ = self.socket.send_to(&pkt, self.peer);
        }
    }
}

/// Build a default `rustls::ClientConfig` for QUIC v1 (TLS 1.3 only, `webpki-roots`).
pub fn default_client_tls_config() -> Arc<rustls::ClientConfig> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("ring supports TLS 1.3")
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"h3".to_vec()];
    cfg.enable_early_data = true;
    Arc::new(cfg)
}
