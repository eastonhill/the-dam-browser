//! Ogg bitstream framing (RFC 3533).
//!
//! An Ogg file is a sequence of *pages*. Each page belongs to one logical
//! stream (identified by its serial number) and carries a slice of that
//! stream's *packets*. A packet is split into 255-byte *segments*; the page
//! header's segment table ("lacing values") gives each segment's length, and
//! a lacing value below 255 ends a packet. A packet may continue on the next
//! page of the same stream (RFC 3533 section 6).
//!
//! This module provides:
//!
//! * [`parse_page`]: parse and CRC-check one page at the start of a buffer;
//! * [`PageReader`]: iterate over the pages of a byte buffer, re-synchronising
//!   on the `OggS` capture pattern when it meets garbage or a bad CRC;
//! * [`PacketReader`]: reassemble packets across pages, per logical stream,
//!   attaching the page granule position to the last packet that ends on it;
//! * [`StreamWriter`]: the reverse, packing packets into pages (used by tests
//!   and handy for any future muxing).

use std::collections::{HashMap, VecDeque};
use std::fmt;

/// Header type flag: this page starts with the continuation of a packet
/// from the previous page (RFC 3533 section 6, `header_type_flag` 0x01).
pub const FLAG_CONTINUED: u8 = 0x01;
/// Header type flag: first page of a logical bitstream ("beginning of
/// stream", 0x02).
pub const FLAG_BOS: u8 = 0x02;
/// Header type flag: last page of a logical bitstream ("end of stream",
/// 0x04).
pub const FLAG_EOS: u8 = 0x04;

/// Size of the fixed part of a page header, before the segment table.
const HEADER_LEN: usize = 27;

/// Why a page could not be parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OggError {
    /// The buffer ends before the page does. More data may complete it.
    Truncated,
    /// The buffer does not start with the capture pattern `OggS`.
    BadCapture,
    /// `stream_structure_version` is not 0, the only version defined.
    UnsupportedVersion(u8),
    /// The page CRC does not match its contents.
    BadCrc,
}

impl fmt::Display for OggError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OggError::Truncated => write!(f, "truncated Ogg page"),
            OggError::BadCapture => write!(f, "missing OggS capture pattern"),
            OggError::UnsupportedVersion(v) => write!(f, "unsupported Ogg version {v}"),
            OggError::BadCrc => write!(f, "Ogg page CRC mismatch"),
        }
    }
}

impl std::error::Error for OggError {}

/// One parsed page, borrowing its segment table and body from the input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page<'a> {
    /// The `header_type_flag` byte ([`FLAG_CONTINUED`], [`FLAG_BOS`],
    /// [`FLAG_EOS`]).
    pub header_type: u8,
    /// Codec-defined position of the last packet that ends on this page, or
    /// -1 when no packet ends here. For Vorbis it is the number of PCM
    /// samples (per channel) decodable up to and including that packet.
    pub granule_position: i64,
    /// Serial number of the logical stream this page belongs to.
    pub serial: u32,
    /// Page sequence number within the logical stream; gaps mean lost pages.
    pub sequence: u32,
    /// The segment table: one lacing value per segment.
    pub lacing: &'a [u8],
    /// The page body: all segments back to back.
    pub body: &'a [u8],
}

impl Page<'_> {
    /// True when the first segment continues a packet from the previous page.
    pub fn is_continued(&self) -> bool {
        self.header_type & FLAG_CONTINUED != 0
    }

    /// True for the first page of a logical stream.
    pub fn is_bos(&self) -> bool {
        self.header_type & FLAG_BOS != 0
    }

    /// True for the last page of a logical stream.
    pub fn is_eos(&self) -> bool {
        self.header_type & FLAG_EOS != 0
    }
}

/// Lookup table for the Ogg CRC: the CRC-32 generator polynomial 0x04c11db7,
/// processed most significant bit first, with initial value 0 and no final
/// XOR (RFC 3533 section 6, "CRC_checksum").
const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut r = (i as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            r = if r & 0x8000_0000 != 0 {
                (r << 1) ^ 0x04c1_1db7
            } else {
                r << 1
            };
            bit += 1;
        }
        table[i] = r;
        i += 1;
    }
    table
};

/// Continue an Ogg CRC over `data`, starting from `crc`.
fn crc_update(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc = (crc << 8) ^ CRC_TABLE[((crc >> 24) as u8 ^ b) as usize];
    }
    crc
}

/// The Ogg CRC of `data` (polynomial 0x04c11db7, initial value 0, no
/// reflection, no final XOR).
pub fn crc32(data: &[u8]) -> u32 {
    crc_update(0, data)
}

/// Parse one page at the start of `data`.
///
/// Returns the page and the number of bytes it occupies. The CRC is checked
/// over the whole page with the checksum field taken as zero, as RFC 3533
/// section 6 specifies.
pub fn parse_page(data: &[u8]) -> Result<(Page<'_>, usize), OggError> {
    if data.len() < 4 {
        return Err(OggError::Truncated);
    }
    if &data[..4] != b"OggS" {
        return Err(OggError::BadCapture);
    }
    if data.len() < HEADER_LEN {
        return Err(OggError::Truncated);
    }
    if data[4] != 0 {
        return Err(OggError::UnsupportedVersion(data[4]));
    }
    let header_type = data[5];
    let granule_position = i64::from_le_bytes(le_bytes::<8>(&data[6..14]));
    let serial = u32::from_le_bytes(le_bytes::<4>(&data[14..18]));
    let sequence = u32::from_le_bytes(le_bytes::<4>(&data[18..22]));
    let stored_crc = u32::from_le_bytes(le_bytes::<4>(&data[22..26]));
    let segments = data[26] as usize;
    let header_len = HEADER_LEN + segments;
    if data.len() < header_len {
        return Err(OggError::Truncated);
    }
    let lacing = &data[HEADER_LEN..header_len];
    let body_len: usize = lacing.iter().map(|&l| l as usize).sum();
    let total = header_len + body_len;
    if data.len() < total {
        return Err(OggError::Truncated);
    }
    let mut crc = crc_update(0, &data[..22]);
    crc = crc_update(crc, &[0, 0, 0, 0]);
    crc = crc_update(crc, &data[26..total]);
    if crc != stored_crc {
        return Err(OggError::BadCrc);
    }
    let page = Page {
        header_type,
        granule_position,
        serial,
        sequence,
        lacing,
        body: &data[header_len..total],
    };
    Ok((page, total))
}

/// Copy a slice of exactly `N` bytes into an array (the callers slice with
/// constant bounds that have already been length-checked).
fn le_bytes<const N: usize>(s: &[u8]) -> [u8; N] {
    let mut out = [0u8; N];
    out.copy_from_slice(&s[..N]);
    out
}

/// Iterates over the pages in a buffer.
///
/// Bytes that are not a valid page (no capture pattern, bad CRC, unknown
/// version) are skipped by searching for the next `OggS`, which is how RFC
/// 3533 section 6 intends a reader to regain sync. Iteration ends at the end
/// of the buffer or at a page that is cut short.
pub struct PageReader<'a> {
    data: &'a [u8],
    pos: usize,
    skipped: usize,
}

impl<'a> PageReader<'a> {
    /// Start reading pages at the beginning of `data`.
    pub fn new(data: &'a [u8]) -> Self {
        PageReader {
            data,
            pos: 0,
            skipped: 0,
        }
    }

    /// Number of bytes skipped so far while looking for valid pages.
    pub fn skipped_bytes(&self) -> usize {
        self.skipped
    }

    /// Byte offset of the next unread byte. After iteration ends, anything
    /// from here on is an incomplete page.
    pub fn position(&self) -> usize {
        self.pos
    }
}

impl<'a> Iterator for PageReader<'a> {
    type Item = Page<'a>;

    fn next(&mut self) -> Option<Page<'a>> {
        while self.pos < self.data.len() {
            match parse_page(&self.data[self.pos..]) {
                Ok((page, len)) => {
                    self.pos += len;
                    return Some(page);
                }
                Err(OggError::Truncated) => return None,
                Err(_) => {
                    // Resync: look for the next capture pattern after this byte.
                    let rest = &self.data[self.pos + 1..];
                    let next = rest.windows(4).position(|w| w == b"OggS");
                    let step = match next {
                        Some(i) => i + 1,
                        None => self.data.len() - self.pos,
                    };
                    self.skipped += step;
                    self.pos += step;
                }
            }
        }
        None
    }
}

/// A complete packet of one logical stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    /// Serial number of the logical stream.
    pub serial: u32,
    /// Packet payload.
    pub data: Vec<u8>,
    /// The page granule position, on the last packet that ends on a page
    /// (RFC 3533 section 6); `None` for other packets.
    pub granule_position: Option<i64>,
    /// True for the first packet of the logical stream.
    pub bos: bool,
    /// True for the last packet ending on an end-of-stream page.
    pub eos: bool,
    /// Zero-based index of this packet within its stream.
    pub index: u64,
    /// True when pages were lost just before this packet (sequence gap or a
    /// dangling continuation), so decoder state may need a reset.
    pub after_gap: bool,
}

/// Per-stream reassembly state.
#[derive(Default)]
struct StreamState {
    /// Bytes of a packet still waiting for its final segment.
    partial: Vec<u8>,
    /// True when `partial` holds the start of a packet that continues on a
    /// later page.
    in_packet: bool,
    last_sequence: Option<u32>,
    packets: u64,
    gap: bool,
}

/// Reassembles packets from pages, for any number of interleaved logical
/// streams (RFC 3533 section 4 "multiplexing").
#[derive(Default)]
pub struct PacketReader {
    streams: HashMap<u32, StreamState>,
    ready: VecDeque<Packet>,
}

impl PacketReader {
    /// A reader with no pages yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one page; any packets it completes become available from
    /// [`PacketReader::next_packet`].
    pub fn push_page(&mut self, page: &Page<'_>) {
        let st = self.streams.entry(page.serial).or_default();
        if let Some(last) = st.last_sequence {
            if page.sequence != last.wrapping_add(1) {
                // Lost pages: whatever we were assembling is incomplete.
                st.partial.clear();
                st.in_packet = false;
                st.gap = true;
            }
        }
        st.last_sequence = Some(page.sequence);

        // A continued page with nothing pending (we started mid-stream or
        // lost the start) carries a tail we cannot use; a non-continued page
        // while something is pending means the rest of that packet was lost.
        let mut skip_tail = false;
        if page.is_continued() {
            if !st.in_packet {
                skip_tail = true;
                st.gap = st.packets > 0 || st.gap;
            }
        } else if st.in_packet {
            st.partial.clear();
            st.in_packet = false;
            st.gap = true;
        }

        let first_new = self.ready.len();
        let mut offset = 0usize;
        for &lace in page.lacing {
            let seg = &page.body[offset..offset + lace as usize];
            offset += lace as usize;
            if skip_tail {
                if lace < 255 {
                    skip_tail = false;
                }
                continue;
            }
            st.partial.extend_from_slice(seg);
            st.in_packet = true;
            if lace < 255 {
                let data = std::mem::take(&mut st.partial);
                st.in_packet = false;
                self.ready.push_back(Packet {
                    serial: page.serial,
                    data,
                    granule_position: None,
                    bos: st.packets == 0,
                    eos: false,
                    index: st.packets,
                    after_gap: std::mem::take(&mut st.gap),
                });
                st.packets += 1;
            }
        }
        if self.ready.len() > first_new {
            if let Some(last) = self.ready.back_mut() {
                if page.granule_position != -1 {
                    last.granule_position = Some(page.granule_position);
                }
                last.eos = page.is_eos();
            }
        }
    }

    /// Take the next completed packet, in page order.
    pub fn next_packet(&mut self) -> Option<Packet> {
        self.ready.pop_front()
    }
}

/// Read every packet of every logical stream in `data`, in order.
pub fn read_packets(data: &[u8]) -> Vec<Packet> {
    let mut reader = PacketReader::new();
    let mut out = Vec::new();
    for page in PageReader::new(data) {
        reader.push_page(&page);
        while let Some(p) = reader.next_packet() {
            out.push(p);
        }
    }
    out
}

/// Serialise one page (RFC 3533 section 6), computing its CRC.
///
/// `lacing` must have at most 255 entries and sum to `body.len()`.
pub fn write_page(
    header_type: u8,
    granule_position: i64,
    serial: u32,
    sequence: u32,
    lacing: &[u8],
    body: &[u8],
) -> Vec<u8> {
    debug_assert!(lacing.len() <= 255);
    debug_assert_eq!(lacing.iter().map(|&l| l as usize).sum::<usize>(), body.len());
    let mut out = Vec::with_capacity(HEADER_LEN + lacing.len() + body.len());
    out.extend_from_slice(b"OggS");
    out.push(0);
    out.push(header_type);
    out.extend_from_slice(&granule_position.to_le_bytes());
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&sequence.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.push(lacing.len() as u8);
    out.extend_from_slice(lacing);
    out.extend_from_slice(body);
    let crc = crc32(&out);
    out[22..26].copy_from_slice(&crc.to_le_bytes());
    out
}

/// Packs the packets of one logical stream into pages.
///
/// Packets accumulate on the current page until [`StreamWriter::flush_page`]
/// is called or the page's segment table is full (255 entries), in which case
/// a page is emitted automatically and the packet continues on the next one.
pub struct StreamWriter {
    serial: u32,
    sequence: u32,
    lacing: Vec<u8>,
    body: Vec<u8>,
    /// Granule of the last packet that ended on the current page.
    granule: Option<i64>,
    /// The current page starts with the tail of a packet.
    continued: bool,
    out: Vec<u8>,
}

impl StreamWriter {
    /// A writer for the logical stream `serial`.
    pub fn new(serial: u32) -> Self {
        StreamWriter {
            serial,
            sequence: 0,
            lacing: Vec::new(),
            body: Vec::new(),
            granule: None,
            continued: false,
            out: Vec::new(),
        }
    }

    /// Append a packet whose granule position (after it) is `granule`.
    pub fn add_packet(&mut self, data: &[u8], granule: i64) {
        let mut rest = data;
        loop {
            if self.lacing.len() == 255 {
                self.emit(false, true);
            }
            let take = rest.len().min(255);
            self.lacing.push(take as u8);
            self.body.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if take < 255 {
                break;
            }
        }
        self.granule = Some(granule);
    }

    /// End the current page (if it holds anything).
    pub fn flush_page(&mut self) {
        if !self.lacing.is_empty() {
            self.emit(false, false);
        }
    }

    /// Emit the final page with the end-of-stream flag and return all bytes.
    pub fn finish(mut self) -> Vec<u8> {
        self.emit(true, false);
        self.out
    }

    /// Bytes of the pages emitted so far.
    pub fn bytes(&self) -> &[u8] {
        &self.out
    }

    fn emit(&mut self, eos: bool, mid_packet: bool) {
        let mut flags = 0;
        if self.continued {
            flags |= FLAG_CONTINUED;
        }
        if self.sequence == 0 {
            flags |= FLAG_BOS;
        }
        if eos {
            flags |= FLAG_EOS;
        }
        let page = write_page(
            flags,
            self.granule.unwrap_or(-1),
            self.serial,
            self.sequence,
            &self.lacing,
            &self.body,
        );
        self.out.extend_from_slice(&page);
        self.sequence += 1;
        self.lacing.clear();
        self.body.clear();
        self.granule = None;
        self.continued = mid_packet;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bit-at-a-time CRC, written straight from the definition, to check the
    /// table-driven one.
    fn crc_bitwise(data: &[u8]) -> u32 {
        let mut crc = 0u32;
        for &b in data {
            crc ^= (b as u32) << 24;
            for _ in 0..8 {
                crc = if crc & 0x8000_0000 != 0 {
                    (crc << 1) ^ 0x04c1_1db7
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    #[test]
    fn crc_matches_definition() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), crc_bitwise(b"123456789"));
        // Published check value for this CRC variant (poly 04C11DB7, init 0,
        // no reflection, no xorout).
        assert_eq!(crc32(b"123456789"), 0x89A1_897F);
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7 + 3) as u8).collect();
        assert_eq!(crc32(&data), crc_bitwise(&data));
    }

    #[test]
    fn page_round_trip() {
        let bytes = write_page(FLAG_BOS, 1234, 0xdead_beef, 7, &[3, 0], b"abc");
        let (page, len) = parse_page(&bytes).unwrap();
        assert_eq!(len, bytes.len());
        assert!(page.is_bos() && !page.is_eos() && !page.is_continued());
        assert_eq!(page.granule_position, 1234);
        assert_eq!(page.serial, 0xdead_beef);
        assert_eq!(page.sequence, 7);
        assert_eq!(page.lacing, &[3, 0]);
        assert_eq!(page.body, b"abc");
    }

    #[test]
    fn page_errors() {
        let mut bytes = write_page(0, 0, 1, 0, &[2], b"hi");
        assert_eq!(parse_page(&bytes[..10]).unwrap_err(), OggError::Truncated);
        assert_eq!(
            parse_page(&bytes[..bytes.len() - 1]).unwrap_err(),
            OggError::Truncated
        );
        assert_eq!(parse_page(b"NotOgg-at-all").unwrap_err(), OggError::BadCapture);
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        assert_eq!(parse_page(&bytes).unwrap_err(), OggError::BadCrc);
        let mut v1 = write_page(0, 0, 1, 0, &[], b"");
        v1[4] = 1;
        assert_eq!(
            parse_page(&v1).unwrap_err(),
            OggError::UnsupportedVersion(1)
        );
    }

    #[test]
    fn packets_across_pages_and_granules() {
        let sizes = [0usize, 1, 254, 255, 256, 510, 140_000, 3];
        let packets: Vec<Vec<u8>> = sizes
            .iter()
            .enumerate()
            .map(|(k, &n)| (0..n).map(|i| (i * 31 + k) as u8).collect())
            .collect();
        let mut w = StreamWriter::new(42);
        for (k, p) in packets.iter().enumerate() {
            w.add_packet(p, 100 * (k as i64 + 1));
            if k == 2 {
                w.flush_page();
            }
        }
        let bytes = w.finish();

        // The 140 000-byte packet needs 550 segments, so it spans three pages,
        // the middle one holding no packet end.
        let pages: Vec<Page> = PageReader::new(&bytes).collect();
        assert!(pages.len() >= 3);
        assert!(pages[0].is_bos());
        assert!(pages.last().unwrap().is_eos());
        assert!(pages.iter().any(|p| p.is_continued()));
        // A page on which no packet ends carries granule -1.
        assert!(pages.iter().any(|p| p.granule_position == -1));

        let got = read_packets(&bytes);
        assert_eq!(got.len(), packets.len());
        for (k, (g, want)) in got.iter().zip(&packets).enumerate() {
            assert_eq!(&g.data, want, "packet {k}");
            assert_eq!(g.serial, 42);
            assert_eq!(g.index, k as u64);
            assert!(!g.after_gap);
        }
        assert!(got[0].bos);
        assert!(got.last().unwrap().eos);
        // Packet 2 ended the first page (flushed), so it carries granule 300.
        assert_eq!(got[2].granule_position, Some(300));
        assert_eq!(got[1].granule_position, None);
        assert_eq!(got.last().unwrap().granule_position, Some(800));
    }

    #[test]
    fn resync_after_garbage_and_corruption() {
        let mut w = StreamWriter::new(1);
        w.add_packet(b"first", 1);
        w.flush_page();
        w.add_packet(b"second", 2);
        w.flush_page();
        w.add_packet(b"third", 3);
        let page_bytes = w.finish();

        let mut data = b"junk before OggS-but-not-really".to_vec();
        let prefix = data.len();
        data.extend_from_slice(&page_bytes);
        // Corrupt the body of the second page so its CRC fails.
        let first_len = parse_page(&page_bytes).unwrap().1;
        let (p2, _) = parse_page(&page_bytes[first_len..]).unwrap();
        assert_eq!(p2.body, b"second");
        let body_at = prefix + first_len + HEADER_LEN + 1;
        data[body_at] ^= 0xff;

        let mut reader = PageReader::new(&data);
        let pages: Vec<Page> = reader.by_ref().collect();
        assert_eq!(pages.len(), 2);
        assert!(reader.skipped_bytes() > 0);

        let got = read_packets(&data);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].data, b"first");
        assert_eq!(got[1].data, b"third");
        // The sequence gap is reported on the packet after the lost page.
        assert!(got[1].after_gap);
    }

    #[test]
    fn interleaved_streams() {
        let a = write_page(FLAG_BOS, 0, 1, 0, &[1], b"a");
        let b = write_page(FLAG_BOS, 0, 2, 0, &[1], b"b");
        let a2 = write_page(FLAG_EOS, 5, 1, 1, &[2], b"aa");
        let data = [a, b, a2].concat();
        let got = read_packets(&data);
        let serials: Vec<u32> = got.iter().map(|p| p.serial).collect();
        assert_eq!(serials, vec![1, 2, 1]);
        assert!(got[0].bos && got[1].bos && !got[2].bos);
        assert!(got[2].eos);
        assert_eq!(got[2].granule_position, Some(5));
    }

    #[test]
    fn continuation_without_start_is_dropped() {
        // A page that begins mid-packet (as when starting to read in the
        // middle of a stream): the tail segment is discarded.
        let page = write_page(FLAG_CONTINUED, 9, 3, 10, &[255, 4, 2], &[7u8; 261]);
        let got = read_packets(&page);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].data, vec![7u8; 2]);
        assert_eq!(got[0].granule_position, Some(9));
    }
}
