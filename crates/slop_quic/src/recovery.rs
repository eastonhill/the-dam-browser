//! QUIC Loss Detection, RTT Estimation, ACK Tracking, and NewReno Congestion Control (RFC 9002).

use crate::frame::{AckRange, Frame};
use crate::packet::PnSpace;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

const INITIAL_RTT: Duration = Duration::from_millis(333);
const GRANULARITY: Duration = Duration::from_millis(1);
const PACKET_THRESHOLD: u64 = 3;
const MAX_DATAGRAM_SIZE: usize = 1350;
/// RFC 9002 §7.2: `min(10 * max_datagram_size, max(2 * max_datagram_size, 14720))`
const INITIAL_WINDOW: usize = 14_720;
const MIN_WINDOW: usize = 2 * MAX_DATAGRAM_SIZE;
const DELAYED_ACK_THRESHOLD: usize = 2;
const DELAYED_ACK_TIMEOUT: Duration = Duration::from_millis(20);

/// Data carried by a sent packet that may need retransmission if lost.
#[derive(Clone, Debug)]
pub enum RetransmitItem {
    Crypto {
        offset: u64,
        data: Vec<u8>,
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
    ResetStream {
        stream_id: u64,
        error_code: u64,
        final_size: u64,
    },
    StopSending {
        stream_id: u64,
        error_code: u64,
    },
}

#[derive(Clone, Debug)]
pub struct SentPacket {
    pub pn: u64,
    pub sent_at: Instant,
    pub size: usize,
    pub ack_eliciting: bool,
    pub in_flight: bool,
    pub items: Vec<RetransmitItem>,
}

/// Per-packet-number-space tracking for sent and received packet numbers.
pub struct SpaceState {
    pub next_pn: u64,
    pub largest_acked: Option<u64>,
    pub largest_recv: Option<u64>,
    pub largest_recv_time: Option<Instant>,
    pub sent: BTreeMap<u64, SentPacket>,
    pub recv_pns: BTreeSet<u64>,
    pub ack_needed: bool,
    pub ack_eliciting_since_ack: usize,
    pub ack_deadline: Option<Instant>,
    pub ack_eliciting_in_flight: usize,
    pub time_of_last_ack_eliciting: Option<Instant>,
    pub loss_time: Option<Instant>,
    pub discarded: bool,
}

impl Default for SpaceState {
    fn default() -> Self {
        Self {
            next_pn: 0,
            largest_acked: None,
            largest_recv: None,
            largest_recv_time: None,
            sent: BTreeMap::new(),
            recv_pns: BTreeSet::new(),
            ack_needed: false,
            ack_eliciting_since_ack: 0,
            ack_deadline: None,
            ack_eliciting_in_flight: 0,
            time_of_last_ack_eliciting: None,
            loss_time: None,
            discarded: false,
        }
    }
}

impl SpaceState {
    pub fn alloc_pn(&mut self) -> u64 {
        let pn = self.next_pn;
        self.next_pn += 1;
        pn
    }

    pub fn on_packet_received(
        &mut self,
        pn: u64,
        ack_eliciting: bool,
        immediate_ack: bool,
        now: Instant,
    ) -> bool {
        if !self.recv_pns.insert(pn) {
            return false; // Duplicate packet
        }
        // Cap stored history to avoid unbounded growth on long connections.
        while self.recv_pns.len() > 2048 {
            if let Some(&first) = self.recv_pns.first() {
                self.recv_pns.remove(&first);
            }
        }
        let prev_largest = self.largest_recv;
        let out_of_order = prev_largest.map_or(false, |l| pn != l + 1);
        if prev_largest.map_or(true, |l| pn > l) {
            self.largest_recv = Some(pn);
            self.largest_recv_time = Some(now);
        }
        if ack_eliciting {
            self.ack_eliciting_since_ack += 1;
            if immediate_ack || out_of_order || self.ack_eliciting_since_ack >= DELAYED_ACK_THRESHOLD {
                self.ack_needed = true;
                self.ack_deadline = None;
            } else if self.ack_deadline.is_none() {
                self.ack_deadline = Some(now + DELAYED_ACK_TIMEOUT);
            }
        }
        true
    }

    /// Whether an ACK frame should be emitted now (`piggyback`: we are sending other frames anyway).
    pub fn should_send_ack(&self, now: Instant, piggyback: bool) -> bool {
        if self.ack_needed {
            return true;
        }
        if self.ack_eliciting_since_ack > 0 {
            if piggyback {
                return true;
            }
            if let Some(d) = self.ack_deadline {
                if now >= d {
                    return true;
                }
            }
        }
        false
    }

    /// Build an RFC 9000 §19.3 ACK frame covering received packet numbers.
    pub fn build_ack(&mut self, now: Instant, ack_delay_exp: u64) -> Option<Frame> {
        let largest = self.largest_recv?;
        let mut ranges = Vec::new();
        let mut iter = self.recv_pns.iter().rev();
        let mut end = *iter.next()?;
        let mut start = end;
        for &pn in iter {
            if pn + 1 == start {
                start = pn;
            } else {
                ranges.push(AckRange { start, end });
                if ranges.len() >= 32 {
                    break;
                }
                end = pn;
                start = pn;
            }
        }
        if ranges.len() < 32 {
            ranges.push(AckRange { start, end });
        }
        let delay_us = self
            .largest_recv_time
            .map_or(0, |t| now.saturating_duration_since(t).as_micros() as u64);
        let delay = delay_us >> (ack_delay_exp.min(20) as u32);
        self.ack_needed = false;
        self.ack_eliciting_since_ack = 0;
        self.ack_deadline = None;
        Some(Frame::Ack {
            largest,
            delay,
            ranges,
            ecn: None,
        })
    }
}

/// Connection-wide RFC 9002 recovery & congestion control state.
pub struct Recovery {
    pub spaces: [SpaceState; 3],
    pub smoothed_rtt: Duration,
    pub rttvar: Duration,
    pub min_rtt: Option<Duration>,
    pub latest_rtt: Duration,
    pub max_ack_delay: Duration,
    pub pto_count: u32,
    pub bytes_in_flight: usize,
    pub cwnd: usize,
    pub ssthresh: usize,
    pub recovery_start: Option<Instant>,
    pub handshake_confirmed: bool,
}

impl Default for Recovery {
    fn default() -> Self {
        Self {
            spaces: [
                SpaceState::default(),
                SpaceState::default(),
                SpaceState::default(),
            ],
            smoothed_rtt: INITIAL_RTT,
            rttvar: INITIAL_RTT / 2,
            min_rtt: None,
            latest_rtt: INITIAL_RTT,
            max_ack_delay: Duration::from_millis(25),
            pto_count: 0,
            bytes_in_flight: 0,
            cwnd: INITIAL_WINDOW,
            ssthresh: usize::MAX,
            recovery_start: None,
            handshake_confirmed: false,
        }
    }
}

impl Recovery {
    #[inline]
    pub fn space(&self, s: PnSpace) -> &SpaceState {
        &self.spaces[s as usize]
    }

    #[inline]
    pub fn space_mut(&mut self, s: PnSpace) -> &mut SpaceState {
        &mut self.spaces[s as usize]
    }

    pub fn can_send(&self, bytes: usize) -> bool {
        self.bytes_in_flight + bytes <= self.cwnd
    }

    pub fn available_cwnd(&self) -> usize {
        self.cwnd.saturating_sub(self.bytes_in_flight)
    }

    pub fn on_packet_sent(
        &mut self,
        space: PnSpace,
        pn: u64,
        size: usize,
        ack_eliciting: bool,
        in_flight: bool,
        items: Vec<RetransmitItem>,
        now: Instant,
    ) {
        let sp = &mut self.spaces[space as usize];
        if ack_eliciting {
            sp.ack_eliciting_in_flight += 1;
            sp.time_of_last_ack_eliciting = Some(now);
        }
        if in_flight {
            self.bytes_in_flight += size;
        }
        sp.sent.insert(
            pn,
            SentPacket {
                pn,
                sent_at: now,
                size,
                ack_eliciting,
                in_flight,
                items,
            },
        );
    }

    fn update_rtt(&mut self, latest: Duration, ack_delay: Duration) {
        self.latest_rtt = latest;
        match self.min_rtt {
            None => {
                self.min_rtt = Some(latest);
                self.smoothed_rtt = latest;
                self.rttvar = latest / 2;
            }
            Some(min_rtt) => {
                let min_rtt = min_rtt.min(latest);
                self.min_rtt = Some(min_rtt);
                let adj_delay = if self.handshake_confirmed {
                    ack_delay.min(self.max_ack_delay)
                } else {
                    ack_delay
                };
                let adjusted = if latest >= min_rtt + adj_delay {
                    latest - adj_delay
                } else {
                    latest
                };
                let diff = self.smoothed_rtt.abs_diff(adjusted);
                self.rttvar = (3 * self.rttvar + diff) / 4;
                self.smoothed_rtt = (7 * self.smoothed_rtt + adjusted) / 8;
            }
        }
    }

    /// Process an incoming ACK frame; returns lost items that need retransmission.
    pub fn on_ack_received(
        &mut self,
        space: PnSpace,
        largest: u64,
        ack_delay: Duration,
        ranges: &[AckRange],
        now: Instant,
    ) -> Vec<RetransmitItem> {
        let sp = &mut self.spaces[space as usize];
        if sp.discarded {
            return Vec::new();
        }
        sp.largest_acked = Some(sp.largest_acked.map_or(largest, |l| l.max(largest)));

        let mut newly_acked = Vec::new();
        for r in ranges {
            let pns: Vec<u64> = sp.sent.range(r.start..=r.end).map(|(&k, _)| k).collect();
            for pn in pns {
                if let Some(pkt) = sp.sent.remove(&pn) {
                    newly_acked.push(pkt);
                }
            }
        }
        if newly_acked.is_empty() {
            return Vec::new();
        }

        let mut ack_eliciting_acked = false;
        let mut largest_newly_acked: Option<&SentPacket> = None;
        for pkt in &newly_acked {
            if pkt.ack_eliciting {
                ack_eliciting_acked = true;
                sp.ack_eliciting_in_flight = sp.ack_eliciting_in_flight.saturating_sub(1);
            }
            if pkt.in_flight {
                self.bytes_in_flight = self.bytes_in_flight.saturating_sub(pkt.size);
            }
            if largest_newly_acked.map_or(true, |cur| pkt.pn > cur.pn) {
                largest_newly_acked = Some(pkt);
            }
        }

        if let Some(l) = largest_newly_acked {
            if l.pn == largest && ack_eliciting_acked {
                let latest = now.saturating_duration_since(l.sent_at);
                self.update_rtt(latest, ack_delay);
            }
        }

        // NewReno congestion window growth (RFC 9002 §7.3).
        for pkt in &newly_acked {
            if !pkt.in_flight {
                continue;
            }
            if self.recovery_start.map_or(false, |rs| pkt.sent_at <= rs) {
                continue;
            }
            if self.cwnd < self.ssthresh {
                self.cwnd += pkt.size;
            } else {
                self.cwnd += (MAX_DATAGRAM_SIZE * pkt.size) / self.cwnd.max(1);
            }
        }
        self.pto_count = 0;

        self.detect_lost_packets(space, now)
    }

    /// Detect lost packets in `space` by packet threshold (3) and time threshold (9/8 RTT).
    pub fn detect_lost_packets(&mut self, space: PnSpace, now: Instant) -> Vec<RetransmitItem> {
        let sp = &mut self.spaces[space as usize];
        let Some(largest_acked) = sp.largest_acked else {
            return Vec::new();
        };
        let loss_delay = (self.latest_rtt.max(self.smoothed_rtt) * 9 / 8).max(GRANULARITY);
        let lost_send_time = now.checked_sub(loss_delay);

        let mut lost_pns = Vec::new();
        let mut earliest_loss: Option<Instant> = None;

        for (&pn, pkt) in &sp.sent {
            if pn > largest_acked {
                continue;
            }
            let by_time = lost_send_time.map_or(false, |t| pkt.sent_at <= t);
            let by_pn = largest_acked >= pn + PACKET_THRESHOLD;
            if by_time || by_pn {
                lost_pns.push(pn);
            } else {
                let t = pkt.sent_at + loss_delay;
                earliest_loss = Some(earliest_loss.map_or(t, |e| e.min(t)));
            }
        }
        sp.loss_time = earliest_loss;

        let mut retransmits = Vec::new();
        let mut largest_lost_time: Option<Instant> = None;
        for pn in lost_pns {
            if let Some(pkt) = sp.sent.remove(&pn) {
                if pkt.ack_eliciting {
                    sp.ack_eliciting_in_flight = sp.ack_eliciting_in_flight.saturating_sub(1);
                }
                if pkt.in_flight {
                    self.bytes_in_flight = self.bytes_in_flight.saturating_sub(pkt.size);
                    largest_lost_time =
                        Some(largest_lost_time.map_or(pkt.sent_at, |t| t.max(pkt.sent_at)));
                }
                retransmits.extend(pkt.items);
            }
        }

        if let Some(lost_at) = largest_lost_time {
            if self.recovery_start.map_or(true, |rs| lost_at > rs) {
                self.recovery_start = Some(now);
                self.cwnd = (self.cwnd / 2).max(MIN_WINDOW);
                self.ssthresh = self.cwnd;
            }
        }

        retransmits
    }

    pub fn pto_duration(&self) -> Duration {
        let base = self.smoothed_rtt
            + (4 * self.rttvar).max(GRANULARITY)
            + if self.handshake_confirmed {
                self.max_ack_delay
            } else {
                Duration::ZERO
            };
        let shift = self.pto_count.min(6);
        (base * (1u32 << shift)).min(Duration::from_secs(10))
    }

    /// Next loss-detection or PTO timer deadline across all active spaces.
    pub fn next_timer(&self) -> Option<(Instant, PnSpace, bool)> {
        // 1. Earliest loss_time across spaces.
        let mut best_loss: Option<(Instant, PnSpace)> = None;
        for s in PnSpace::ALL {
            let sp = &self.spaces[s as usize];
            if sp.discarded {
                continue;
            }
            if let Some(t) = sp.loss_time {
                if best_loss.map_or(true, |(bt, _)| t < bt) {
                    best_loss = Some((t, s));
                }
            }
        }
        if let Some((t, s)) = best_loss {
            return Some((t, s, false));
        }

        // 2. PTO timer.
        let pto = self.pto_duration();
        let mut best_pto: Option<(Instant, PnSpace)> = None;
        for s in PnSpace::ALL {
            let sp = &self.spaces[s as usize];
            if sp.discarded || sp.ack_eliciting_in_flight == 0 {
                continue;
            }
            if s == PnSpace::AppData && !self.handshake_confirmed {
                continue;
            }
            if let Some(last) = sp.time_of_last_ack_eliciting {
                let t = last + pto;
                if best_pto.map_or(true, |(bt, _)| t < bt) {
                    best_pto = Some((t, s));
                }
            }
        }
        best_pto.map(|(t, s)| (t, s, true))
    }

    /// Earliest pending delayed-ACK deadline across active spaces.
    pub fn next_ack_deadline(&self) -> Option<Instant> {
        let mut best: Option<Instant> = None;
        for s in PnSpace::ALL {
            let sp = &self.spaces[s as usize];
            if sp.discarded {
                continue;
            }
            if let Some(d) = sp.ack_deadline {
                best = Some(best.map_or(d, |b| b.min(d)));
            }
        }
        best
    }

    pub fn discard_space(&mut self, space: PnSpace) {
        let sp = &mut self.spaces[space as usize];
        if sp.discarded {
            return;
        }
        for pkt in sp.sent.values() {
            if pkt.in_flight {
                self.bytes_in_flight = self.bytes_in_flight.saturating_sub(pkt.size);
            }
        }
        sp.sent.clear();
        sp.ack_eliciting_in_flight = 0;
        sp.time_of_last_ack_eliciting = None;
        sp.loss_time = None;
        sp.ack_needed = false;
        sp.ack_eliciting_since_ack = 0;
        sp.ack_deadline = None;
        sp.discarded = true;
    }
}
