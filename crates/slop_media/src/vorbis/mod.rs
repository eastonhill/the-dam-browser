//! Vorbis I audio decoder (Xiph.Org "Vorbis I specification").
//!
//! A Vorbis stream starts with three header packets, then audio packets:
//!
//! 1. identification (section 4.2.2): channels, sample rate, block sizes;
//! 2. comment (section 5): vendor string and `KEY=value` tags;
//! 3. setup (section 4.2.4): codebooks, floors, residues, mappings, modes.
//!
//! Each audio packet (section 4.3) encodes one MDCT block of 64 to 8192
//! samples per channel: a floor curve and a residue per channel, combined,
//! inverse-coupled, transformed back to the time domain, windowed, and
//! overlap-added with the previous block. A packet therefore yields audio for
//! the span between the centres of the previous block and its own block; the
//! first packet after the headers (or after [`Decoder::reset`]) yields none.
//!
//! This module only decodes packets. Getting packets out of a container is
//! the job of [`crate::ogg`] (or a WebM demuxer, which stores the three
//! headers in the track's codec private data). Trimming the final packet to
//! the end position given by the last Ogg granule position is left to the
//! caller, which knows the container.
//!
//! ```no_run
//! use slop_media::{ogg, vorbis};
//! # let file: Vec<u8> = Vec::new();
//! let packets = ogg::read_packets(&file);
//! let mut dec = vorbis::Decoder::new(&packets[0].data, &packets[1].data, &packets[2].data)?;
//! let mut pcm = Vec::new();
//! for p in &packets[3..] {
//!     pcm.extend(dec.decode(&p.data)?); // interleaved f32 samples
//! }
//! # Ok::<(), vorbis::VorbisError>(())
//! ```

mod bits;
mod codebook;
mod floor;
mod mdct;
mod residue;
#[cfg(test)]
mod test_encoder;
#[cfg(test)]
mod tests;

use std::f64::consts::PI;
use std::fmt;

use bits::BitReader;
use codebook::{Codebook, SetupBudget, ilog};
use floor::{Floor, Floor0, Floor1};
use mdct::Imdct;
use residue::Residue;

/// Why a header or packet could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VorbisError {
    /// A read went past the end of the packet (section 2.1.4).
    EndOfPacket,
    /// A Huffman codeword matched no entry of its codebook.
    InvalidCodeword,
    /// The packet is not the expected header (wrong type byte or missing
    /// `vorbis` signature).
    NotHeader(&'static str),
    /// A header is malformed or uses a reserved value.
    BadHeader(&'static str),
    /// An audio packet is malformed.
    BadPacket(&'static str),
}

impl fmt::Display for VorbisError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VorbisError::EndOfPacket => write!(f, "unexpected end of Vorbis packet"),
            VorbisError::InvalidCodeword => write!(f, "invalid Huffman codeword"),
            VorbisError::NotHeader(what) => write!(f, "not a Vorbis {what} header"),
            VorbisError::BadHeader(why) => write!(f, "bad Vorbis header: {why}"),
            VorbisError::BadPacket(why) => write!(f, "bad Vorbis audio packet: {why}"),
        }
    }
}

impl std::error::Error for VorbisError {}

/// Turn an end-of-packet inside a header into a header error: headers must
/// be complete (section 4.2.1).
fn header_result<T>(r: Result<T, VorbisError>) -> Result<T, VorbisError> {
    r.map_err(|e| match e {
        VorbisError::EndOfPacket => VorbisError::BadHeader("header packet is truncated"),
        VorbisError::InvalidCodeword => VorbisError::BadHeader("invalid codeword in header"),
        other => other,
    })
}

/// Check the common header prefix (section 4.2.1): a packet type byte and the
/// six bytes `vorbis`.
fn expect_header(r: &mut BitReader, packet_type: u32, what: &'static str) -> Result<(), VorbisError> {
    if r.read(8).ok() != Some(packet_type) {
        return Err(VorbisError::NotHeader(what));
    }
    for &c in b"vorbis" {
        if r.read(8).ok() != Some(c as u32) {
            return Err(VorbisError::NotHeader(what));
        }
    }
    Ok(())
}

/// The identification header (section 4.2.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identification {
    /// Number of channels, 1 to 255. Section 4.3.9 fixes the order of the
    /// first eight layouts (e.g. stereo is left, right; 5.1 is front left,
    /// centre, front right, rear left, rear right, LFE).
    pub channels: u8,
    /// Samples per second.
    pub sample_rate: u32,
    /// Bitrate hints from the encoder; zero or negative when unset.
    pub bitrate_maximum: i32,
    /// Nominal (average) bitrate hint.
    pub bitrate_nominal: i32,
    /// Minimum bitrate hint.
    pub bitrate_minimum: i32,
    /// The short and long block sizes, powers of two from 64 to 8192.
    pub blocksize: [usize; 2],
}

impl Identification {
    /// Parse the identification header packet.
    pub fn parse(packet: &[u8]) -> Result<Identification, VorbisError> {
        header_result(Self::parse_inner(packet))
    }

    fn parse_inner(packet: &[u8]) -> Result<Identification, VorbisError> {
        let mut r = BitReader::new(packet);
        expect_header(&mut r, 1, "identification")?;
        if r.read(32)? != 0 {
            return Err(VorbisError::BadHeader("unsupported vorbis_version"));
        }
        let channels = r.read(8)? as u8;
        let sample_rate = r.read(32)?;
        let bitrate_maximum = r.read(32)? as i32;
        let bitrate_nominal = r.read(32)? as i32;
        let bitrate_minimum = r.read(32)? as i32;
        let b0 = r.read(4)?;
        let b1 = r.read(4)?;
        if !r.read_flag()? {
            return Err(VorbisError::BadHeader("identification framing bit unset"));
        }
        if channels == 0 || sample_rate == 0 {
            return Err(VorbisError::BadHeader("zero channels or sample rate"));
        }
        if !(6..=13).contains(&b0) || !(6..=13).contains(&b1) || b0 > b1 {
            return Err(VorbisError::BadHeader("invalid block sizes"));
        }
        Ok(Identification {
            channels,
            sample_rate,
            bitrate_maximum,
            bitrate_nominal,
            bitrate_minimum,
            blocksize: [1 << b0, 1 << b1],
        })
    }
}

/// The comment header (section 5.2): a vendor string and user comments,
/// conventionally `KEY=value` with case-insensitive keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Comments {
    /// The encoder's vendor string.
    pub vendor: String,
    /// User comments in stream order.
    pub comments: Vec<String>,
}

impl Comments {
    /// Parse the comment header packet. Strings are UTF-8; invalid bytes
    /// are replaced rather than rejected.
    pub fn parse(packet: &[u8]) -> Result<Comments, VorbisError> {
        header_result(Self::parse_inner(packet))
    }

    fn parse_inner(packet: &[u8]) -> Result<Comments, VorbisError> {
        let mut r = BitReader::new(packet);
        expect_header(&mut r, 3, "comment")?;
        let vendor = read_string(&mut r)?;
        let count = r.read(32)?;
        let mut comments = Vec::new();
        for _ in 0..count {
            comments.push(read_string(&mut r)?);
        }
        if !r.read_flag()? {
            return Err(VorbisError::BadHeader("comment framing bit unset"));
        }
        Ok(Comments { vendor, comments })
    }

    /// The values of all comments whose key matches `key`, ignoring ASCII
    /// case (section 5.2.2).
    pub fn get<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.comments.iter().filter_map(move |c| {
            let (k, v) = c.split_once('=')?;
            k.eq_ignore_ascii_case(key).then_some(v)
        })
    }
}

/// A 32-bit length followed by that many bytes.
fn read_string(r: &mut BitReader) -> Result<String, VorbisError> {
    let len = r.read(32)? as usize;
    if len > r.bits_left() / 8 {
        return Err(VorbisError::EndOfPacket);
    }
    let mut bytes = Vec::with_capacity(len);
    for _ in 0..len {
        bytes.push(r.read(8)? as u8);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// A mapping (section 4.2.4, "Mappings"): how channels are coupled and which
/// floor and residue each submap uses.
struct Mapping {
    /// (magnitude channel, angle channel) pairs, in stream order.
    coupling: Vec<(usize, usize)>,
    /// Submap of each channel.
    mux: Vec<usize>,
    /// (floor, residue) of each submap.
    submaps: Vec<(usize, usize)>,
}

impl Mapping {
    fn read(r: &mut BitReader, channels: usize, floors: usize, residues: usize) -> Result<Mapping, VorbisError> {
        if r.read(16)? != 0 {
            return Err(VorbisError::BadHeader("reserved mapping type"));
        }
        let submap_count = if r.read_flag()? { r.read(4)? as usize + 1 } else { 1 };
        let mut coupling = Vec::new();
        if r.read_flag()? {
            let steps = r.read(8)? as usize + 1;
            let bits = ilog(channels as i64 - 1);
            for _ in 0..steps {
                let m = r.read(bits)? as usize;
                let a = r.read(bits)? as usize;
                if m == a || m >= channels || a >= channels {
                    return Err(VorbisError::BadHeader("invalid channel coupling"));
                }
                coupling.push((m, a));
            }
        }
        if r.read(2)? != 0 {
            return Err(VorbisError::BadHeader("mapping reserved field not zero"));
        }
        let mut mux = vec![0usize; channels];
        if submap_count > 1 {
            for m in mux.iter_mut() {
                *m = r.read(4)? as usize;
                if *m >= submap_count {
                    return Err(VorbisError::BadHeader("mapping mux out of range"));
                }
            }
        }
        let mut submaps = Vec::with_capacity(submap_count);
        for _ in 0..submap_count {
            r.read(8)?; // unused time configuration
            let floor = r.read(8)? as usize;
            let residue = r.read(8)? as usize;
            if floor >= floors || residue >= residues {
                return Err(VorbisError::BadHeader("mapping floor or residue out of range"));
            }
            submaps.push((floor, residue));
        }
        Ok(Mapping {
            coupling,
            mux,
            submaps,
        })
    }
}

/// A mode (section 4.2.4, "Modes"): block size and mapping of a packet.
struct Mode {
    long: bool,
    mapping: usize,
}

/// Everything in the setup header.
struct Setup {
    codebooks: Vec<Codebook>,
    floors: Vec<Floor>,
    residues: Vec<Residue>,
    mappings: Vec<Mapping>,
    modes: Vec<Mode>,
}

impl Setup {
    /// Parse the setup header (section 4.2.4).
    fn parse(packet: &[u8], channels: usize) -> Result<Setup, VorbisError> {
        let mut r = BitReader::new(packet);
        expect_header(&mut r, 5, "setup")?;

        let count = r.read(8)? as usize + 1;
        let mut codebooks = Vec::with_capacity(count);
        let mut budget = SetupBudget::new();
        for _ in 0..count {
            codebooks.push(Codebook::read(&mut r, &mut budget)?);
        }

        // Time domain transforms: placeholders that must all be zero.
        let count = r.read(6)? + 1;
        for _ in 0..count {
            if r.read(16)? != 0 {
                return Err(VorbisError::BadHeader("nonzero time domain transform"));
            }
        }

        let count = r.read(6)? as usize + 1;
        let mut floors = Vec::with_capacity(count);
        for _ in 0..count {
            floors.push(match r.read(16)? {
                0 => Floor::Zero(Floor0::read(&mut r, codebooks.len())?),
                1 => Floor::One(Floor1::read(&mut r, codebooks.len())?),
                _ => return Err(VorbisError::BadHeader("reserved floor type")),
            });
        }

        let count = r.read(6)? as usize + 1;
        let mut residues = Vec::with_capacity(count);
        for _ in 0..count {
            let kind = r.read(16)?;
            if kind > 2 {
                return Err(VorbisError::BadHeader("reserved residue type"));
            }
            residues.push(Residue::read(&mut r, kind as u16, &codebooks)?);
        }

        let count = r.read(6)? as usize + 1;
        let mut mappings = Vec::with_capacity(count);
        for _ in 0..count {
            mappings.push(Mapping::read(&mut r, channels, floors.len(), residues.len())?);
        }

        let count = r.read(6)? as usize + 1;
        let mut modes = Vec::with_capacity(count);
        for _ in 0..count {
            let long = r.read_flag()?;
            let window_type = r.read(16)?;
            let transform_type = r.read(16)?;
            let mapping = r.read(8)? as usize;
            if window_type != 0 || transform_type != 0 {
                return Err(VorbisError::BadHeader("reserved window or transform type"));
            }
            if mapping >= mappings.len() {
                return Err(VorbisError::BadHeader("mode mapping out of range"));
            }
            modes.push(Mode { long, mapping });
        }

        if !r.read_flag()? {
            return Err(VorbisError::BadHeader("setup framing bit unset"));
        }
        Ok(Setup {
            codebooks,
            floors,
            residues,
            mappings,
            modes,
        })
    }
}

/// The right half of the previous block, already windowed, waiting to be
/// overlap-added with the next block.
struct Overlap {
    /// Size of the block it came from.
    n: usize,
    /// One `n/2`-sample tail per channel.
    tails: Vec<Vec<f32>>,
}

/// A Vorbis decoder for one logical stream.
pub struct Decoder {
    ident: Identification,
    comments: Comments,
    setup: Setup,
    imdct: [Imdct; 2],
    /// Window slopes for half-overlaps of each block size: `slope[i]` for `i`
    /// in `0..blocksize/2` rises from near 0 to near 1.
    slopes: [Vec<f32>; 2],
    overlap: Option<Overlap>,
}

impl Decoder {
    /// Set up a decoder from the three header packets.
    pub fn new(ident: &[u8], comment: &[u8], setup: &[u8]) -> Result<Decoder, VorbisError> {
        let ident = Identification::parse(ident)?;
        let comments = Comments::parse(comment)?;
        let setup = header_result(Setup::parse(setup, ident.channels as usize))?;
        let [b0, b1] = ident.blocksize;
        Ok(Decoder {
            imdct: [Imdct::new(b0), Imdct::new(b1)],
            slopes: [window_slope(b0 / 2), window_slope(b1 / 2)],
            ident,
            comments,
            setup,
            overlap: None,
        })
    }

    /// The identification header.
    pub fn identification(&self) -> &Identification {
        &self.ident
    }

    /// The comment header.
    pub fn comments(&self) -> &Comments {
        &self.comments
    }

    /// Number of channels in the interleaved output.
    pub fn channels(&self) -> usize {
        self.ident.channels as usize
    }

    /// Samples per second.
    pub fn sample_rate(&self) -> u32 {
        self.ident.sample_rate
    }

    /// Forget the previous block, as after a seek: the next packet decodes
    /// but returns no samples.
    pub fn reset(&mut self) {
        self.overlap = None;
    }

    /// The block size (in samples per channel) of an audio packet, from its
    /// mode number, without decoding it. Useful for computing granule
    /// positions: a packet of size `n` following one of size `p` produces
    /// `p/4 + n/4` samples.
    pub fn packet_blocksize(&self, packet: &[u8]) -> Option<usize> {
        let mut r = BitReader::new(packet);
        if r.read(1).ok()? != 0 {
            return None;
        }
        let mode = r.read(ilog(self.setup.modes.len() as i64 - 1)).ok()? as usize;
        let mode = self.setup.modes.get(mode)?;
        Some(self.ident.blocksize[mode.long as usize])
    }

    /// Decode one audio packet and return its samples, interleaved by
    /// channel (`[c0, c1, ..., c0, c1, ...]`), nominally in -1.0..=1.0.
    ///
    /// On error the decoder state is unchanged, so the caller may skip the
    /// packet and carry on.
    pub fn decode(&mut self, packet: &[u8]) -> Result<Vec<f32>, VorbisError> {
        let channels = self.channels();
        let setup = &self.setup;
        let mut r = BitReader::new(packet);

        // Section 4.3.1: packet type, mode, window flags.
        if r.read(1).map_err(|_| VorbisError::BadPacket("empty packet"))? != 0 {
            return Err(VorbisError::BadPacket("not an audio packet"));
        }
        let mode_bits = ilog(setup.modes.len() as i64 - 1);
        let mode = r.read(mode_bits)? as usize;
        let mode = setup
            .modes
            .get(mode)
            .ok_or(VorbisError::BadPacket("mode number out of range"))?;
        let long = mode.long;
        let n = self.ident.blocksize[long as usize];
        let (prev_long, next_long) = if long {
            (r.read_flag()?, r.read_flag()?)
        } else {
            (false, false)
        };
        let mapping = &setup.mappings[mode.mapping];
        let half = n / 2;

        // Section 4.3.2: floor curves. `None` means the floor is unused and
        // the channel is silent in this block.
        let mut curves: Vec<Option<Vec<f32>>> = Vec::with_capacity(channels);
        for ch in 0..channels {
            let (floor, _) = mapping.submaps[mapping.mux[ch]];
            curves.push(setup.floors[floor].decode_curve(&mut r, &setup.codebooks, half)?);
        }

        // Section 4.3.3: a coupled pair needs both residues if either
        // channel has a floor.
        let mut no_residue: Vec<bool> = curves.iter().map(|c| c.is_none()).collect();
        for &(m, a) in &mapping.coupling {
            if !no_residue[m] || !no_residue[a] {
                no_residue[m] = false;
                no_residue[a] = false;
            }
        }

        // Section 4.3.4: residues, one submap at a time.
        let mut spectra: Vec<Vec<f32>> = vec![vec![0.0; half]; channels];
        for (s, &(_, residue)) in mapping.submaps.iter().enumerate() {
            let members: Vec<usize> = (0..channels).filter(|&c| mapping.mux[c] == s).collect();
            if members.is_empty() {
                continue;
            }
            let mut vectors: Vec<Vec<f32>> =
                members.iter().map(|&c| std::mem::take(&mut spectra[c])).collect();
            let dnd: Vec<bool> = members.iter().map(|&c| no_residue[c]).collect();
            let result = setup.residues[residue].decode(
                &mut r,
                &setup.codebooks,
                &mut vectors,
                &dnd,
                half,
            );
            for (v, &c) in vectors.into_iter().zip(&members) {
                spectra[c] = v;
            }
            result?;
        }

        // Section 4.3.5: inverse coupling, last step first.
        for &(m, a) in mapping.coupling.iter().rev() {
            let mut mag = std::mem::take(&mut spectra[m]);
            let ang = &mut spectra[a];
            for (mv, av) in mag.iter_mut().zip(ang.iter_mut()) {
                let (mm, aa) = (*mv, *av);
                let (new_m, new_a) = if mm > 0.0 {
                    if aa > 0.0 { (mm, mm - aa) } else { (mm + aa, mm) }
                } else if aa > 0.0 {
                    (mm, mm + aa)
                } else {
                    (mm - aa, mm)
                };
                *mv = new_m;
                *av = new_a;
            }
            spectra[m] = mag;
        }

        // Section 4.3.6: multiply by the floor; unused floors give silence.
        for (spec, curve) in spectra.iter_mut().zip(&curves) {
            match curve {
                Some(c) => spec.iter_mut().zip(c).for_each(|(s, f)| *s *= f),
                None => spec.iter_mut().for_each(|s| *s = 0.0),
            }
        }

        // Section 4.3.7: inverse MDCT and windowing.
        let mut blocks: Vec<Vec<f32>> = Vec::with_capacity(channels);
        for spec in &spectra {
            let mut pcm = vec![0.0f32; n];
            self.imdct[long as usize].inverse(spec, &mut pcm);
            self.apply_window(&mut pcm, long, prev_long, next_long);
            blocks.push(pcm);
        }

        // Section 4.3.8: overlap-add with the previous block and return the
        // samples from its centre to ours.
        let out = match &self.overlap {
            None => Vec::new(),
            Some(prev) => {
                let pn = prev.n;
                let count = pn / 4 + n / 4;
                // Both windows' overlapping slopes are centred on 3/4 of the
                // previous block and 1/4 of the current one.
                let shift = n as isize / 4 - pn as isize / 4;
                let mut out = vec![0.0f32; count * channels];
                for (c, (tail, block)) in prev.tails.iter().zip(&blocks).enumerate() {
                    for t in 0..count {
                        let mut v = tail.get(t).copied().unwrap_or(0.0);
                        let k = t as isize + shift;
                        if k >= 0 && (k as usize) < half {
                            v += block[k as usize];
                        }
                        out[t * channels + c] = v;
                    }
                }
                out
            }
        };
        self.overlap = Some(Overlap {
            n,
            tails: blocks.into_iter().map(|b| b[half..].to_vec()).collect(),
        });
        Ok(out)
    }

    /// Apply the Vorbis window (section 4.3.1) to a block of `pcm.len()`
    /// samples. A long block next to a short one uses a short slope centred
    /// on the long block's quarter point, and is zero outside it.
    fn apply_window(&self, pcm: &mut [f32], long: bool, prev_long: bool, next_long: bool) {
        let n = pcm.len();
        let short = self.ident.blocksize[0];
        let (left_start, left_slope) = if long && !prev_long {
            (n / 4 - short / 4, &self.slopes[0])
        } else {
            (0, &self.slopes[long as usize])
        };
        let (right_start, right_slope) = if long && !next_long {
            (n * 3 / 4 - short / 4, &self.slopes[0])
        } else {
            (n / 2, &self.slopes[long as usize])
        };
        let left_end = left_start + left_slope.len();
        let right_end = right_start + right_slope.len();
        pcm[..left_start].iter_mut().for_each(|s| *s = 0.0);
        for (s, w) in pcm[left_start..left_end].iter_mut().zip(left_slope) {
            *s *= w;
        }
        for (s, w) in pcm[right_start..right_end]
            .iter_mut()
            .zip(right_slope.iter().rev())
        {
            *s *= w;
        }
        pcm[right_end..].iter_mut().for_each(|s| *s = 0.0);
    }
}

/// The rising half of the Vorbis window over `len` samples (section 4.3.1):
/// `sin(pi/2 * sin^2((i + 1/2) / len * pi/2))`. The falling half is the same
/// values reversed. Squared slopes of the two halves sum to one, the
/// Princen-Bradley condition that makes overlap-add reconstruct the signal.
fn window_slope(len: usize) -> Vec<f32> {
    (0..len)
        .map(|i| {
            let x = (i as f64 + 0.5) / len as f64 * PI / 2.0;
            (PI / 2.0 * x.sin().powi(2)).sin() as f32
        })
        .collect()
}
