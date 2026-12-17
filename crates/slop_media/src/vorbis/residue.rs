//! Residues: the fine spectral detail of each channel (Vorbis I
//! specification, section 8).
//!
//! The residue vector of a channel (blocksize/2 values) is split into
//! partitions of `partition_size` values. Each partition has a
//! classification, read from the class book; the classification picks, for
//! each of up to eight passes, a VQ codebook whose vectors are summed into
//! the partition. Residue types differ only in how vectors are laid out:
//!
//! * type 0: a partition's vectors are interleaved with stride
//!   `partition_size / dimensions`;
//! * type 1: vectors are placed one after another;
//! * type 2: all channels are interleaved into one long vector, which is
//!   decoded like type 1 and then split up again.

use super::VorbisError;
use super::bits::BitReader;
use super::codebook::Codebook;

/// A residue configuration from the setup header (section 8.6.1).
pub(crate) struct Residue {
    kind: u16,
    begin: usize,
    end: usize,
    partition_size: usize,
    classifications: usize,
    classbook: usize,
    /// Book for each classification and pass, or -1 when that pass adds
    /// nothing for the classification.
    books: Vec<[i32; 8]>,
}

impl Residue {
    /// Read a residue header of the given type (section 8.6.1).
    pub(crate) fn read(r: &mut BitReader, kind: u16, books: &[Codebook]) -> Result<Residue, VorbisError> {
        let begin = r.read(24)? as usize;
        let end = r.read(24)? as usize;
        let partition_size = r.read(24)? as usize + 1;
        let classifications = r.read(6)? as usize + 1;
        let classbook = r.read(8)? as usize;
        if classbook >= books.len() {
            return Err(VorbisError::BadHeader("residue class book out of range"));
        }
        if books[classbook].dimensions == 0 {
            return Err(VorbisError::BadHeader("residue class book has no dimensions"));
        }
        let mut cascade = Vec::with_capacity(classifications);
        for _ in 0..classifications {
            let low = r.read(3)?;
            let high = if r.read_flag()? { r.read(5)? } else { 0 };
            cascade.push((high << 3) | low);
        }
        let mut class_books = Vec::with_capacity(classifications);
        for &bits in &cascade {
            let mut row = [-1i32; 8];
            for (pass, slot) in row.iter_mut().enumerate() {
                if bits & (1 << pass) != 0 {
                    let b = r.read(8)? as usize;
                    if b >= books.len() {
                        return Err(VorbisError::BadHeader("residue book out of range"));
                    }
                    if !books[b].has_values() || books[b].dimensions == 0 {
                        return Err(VorbisError::BadHeader("residue book has no VQ table"));
                    }
                    *slot = b as i32;
                }
            }
            class_books.push(row);
        }
        Ok(Residue {
            kind,
            begin,
            end,
            partition_size,
            classifications,
            classbook,
            books: class_books,
        })
    }

    /// Decode the residue vectors of the channels in one submap (section
    /// 8.6.2). `vectors` holds one zeroed vector of `half` = blocksize/2
    /// values per channel; channels flagged in `do_not_decode` are left at
    /// zero and read nothing from the stream.
    ///
    /// Running out of packet data part-way is not an error: what was decoded
    /// so far stands and the rest stays zero.
    pub(crate) fn decode(
        &self,
        r: &mut BitReader,
        books: &[Codebook],
        vectors: &mut [Vec<f32>],
        do_not_decode: &[bool],
        half: usize,
    ) -> Result<(), VorbisError> {
        let result = if self.kind == 2 {
            // Section 8.6.4: decode all channels as one interleaved vector
            // with format 1, unless every channel is marked do-not-decode.
            if do_not_decode.iter().all(|&d| d) {
                return Ok(());
            }
            let ch = vectors.len();
            let mut inter = vec![vec![0.0f32; half * ch]];
            let res = self.decode_format(r, books, &mut inter, &[false], half * ch, 1);
            for (i, &v) in inter[0].iter().enumerate() {
                vectors[i % ch][i / ch] = v;
            }
            res
        } else {
            self.decode_format(r, books, vectors, do_not_decode, half, self.kind)
        };
        match result {
            Err(VorbisError::EndOfPacket) | Err(VorbisError::InvalidCodeword) => Ok(()),
            other => other,
        }
    }

    /// The common partition and pass loop (section 8.6.2), with format 0 or
    /// 1 vector placement.
    fn decode_format(
        &self,
        r: &mut BitReader,
        books: &[Codebook],
        vectors: &mut [Vec<f32>],
        do_not_decode: &[bool],
        actual_size: usize,
        format: u16,
    ) -> Result<(), VorbisError> {
        let classbook = &books[self.classbook];
        let per_word = classbook.dimensions;
        let begin = self.begin.min(actual_size);
        let end = self.end.min(actual_size);
        if end <= begin {
            return Ok(());
        }
        let psize = self.partition_size;
        let partitions = (end - begin) / psize;
        if partitions == 0 {
            return Ok(());
        }
        let ch = vectors.len();
        // Room for one class word past the last partition: a final word may
        // describe partitions that do not exist.
        let mut classes = vec![vec![0u8; partitions + per_word]; ch];
        for pass in 0..8 {
            let mut partition = 0;
            while partition < partitions {
                if pass == 0 {
                    for j in 0..ch {
                        if do_not_decode[j] {
                            continue;
                        }
                        let mut temp = classbook.decode_scalar(r)? as usize;
                        for i in (0..per_word).rev() {
                            classes[j][i + partition] = (temp % self.classifications) as u8;
                            temp /= self.classifications;
                        }
                    }
                }
                let mut i = 0;
                while i < per_word && partition < partitions {
                    for j in 0..ch {
                        if do_not_decode[j] {
                            continue;
                        }
                        let class = classes[j][partition] as usize;
                        let book = self.books[class][pass];
                        if book < 0 {
                            continue;
                        }
                        let book = &books[book as usize];
                        let offset = begin + partition * psize;
                        let v = &mut vectors[j][offset..offset + psize];
                        if format == 0 {
                            decode_interleaved(r, book, v)?;
                        } else {
                            decode_contiguous(r, book, v)?;
                        }
                    }
                    partition += 1;
                    i += 1;
                }
            }
        }
        Ok(())
    }
}

/// Format 0 partition decode (section 8.6.3): vector `i` adds its scalar `j`
/// at position `i + j * step`, where `step = n / dimensions`.
fn decode_interleaved(r: &mut BitReader, book: &Codebook, v: &mut [f32]) -> Result<(), VorbisError> {
    let dim = book.dimensions;
    let step = v.len() / dim;
    for i in 0..step {
        let e = book.decode_vector(r)?;
        for (j, &x) in e.iter().enumerate() {
            v[i + j * step] += x;
        }
    }
    Ok(())
}

/// Format 1 partition decode (section 8.6.4): vectors are added one after
/// another.
fn decode_contiguous(r: &mut BitReader, book: &Codebook, v: &mut [f32]) -> Result<(), VorbisError> {
    let mut i = 0;
    while i < v.len() {
        let e = book.decode_vector(r)?;
        for &x in e {
            if i < v.len() {
                v[i] += x;
            }
            i += 1;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vorbis::test_encoder::BitWriter;

    /// Books: 0 = class book (1 dimension, 2 entries, codes '0' and '1'),
    /// 1 = a 2-dimensional VQ book with 4 entries (codes 00..11) whose
    /// vectors are (e, 10e).
    fn books() -> Vec<Codebook> {
        let class = Codebook::from_lengths(&[1, 1], 1, None).unwrap();
        let values: Vec<f32> = (0..4).flat_map(|e| [e as f32, 10.0 * e as f32]).collect();
        let vq = Codebook::from_lengths(&[2, 2, 2, 2], 2, Some(values)).unwrap();
        vec![class, vq]
    }

    fn residue(kind: u16) -> Residue {
        // begin 0, end 8, partition size 4, 2 classes; class 1 uses book 1
        // in pass 0.
        let mut w = BitWriter::new();
        w.write(0, 24);
        w.write(8, 24);
        w.write(3, 24);
        w.write(1, 6);
        w.write(0, 8);
        w.write(0, 3);
        w.write(0, 1);
        w.write(1, 3);
        w.write(0, 1);
        w.write(1, 8);
        let bytes = w.into_bytes();
        Residue::read(&mut BitReader::new(&bytes), kind, &books()).unwrap()
    }

    /// One channel, two partitions: partition 0 has class 1 with vectors
    /// entries 1 and 2, partition 1 has class 0 (silent).
    fn packet() -> Vec<u8> {
        let mut w = BitWriter::new();
        w.write_code(1, 1); // class of partition 0
        w.write_code(1, 2); // entry 1: (1, 10)
        w.write_code(2, 2); // entry 2: (2, 20)
        w.write_code(0, 1); // class of partition 1
        w.into_bytes()
    }

    #[test]
    fn format_0_interleaves() {
        let res = residue(0);
        let mut v = vec![vec![0.0; 8]];
        res.decode(&mut BitReader::new(&packet()), &books(), &mut v, &[false], 8)
            .unwrap();
        // step = 4 / 2 = 2: vector i fills i and i + 2.
        assert_eq!(v[0], vec![1.0, 2.0, 10.0, 20.0, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn format_1_concatenates() {
        let res = residue(1);
        let mut v = vec![vec![0.0; 8]];
        res.decode(&mut BitReader::new(&packet()), &books(), &mut v, &[false], 8)
            .unwrap();
        assert_eq!(v[0], vec![1.0, 10.0, 2.0, 20.0, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn format_2_deinterleaves_channels() {
        // Two channels of 4 values: the interleaved vector has 8 values, the
        // same two partitions as above.
        let res = residue(2);
        let mut v = vec![vec![0.0; 4], vec![0.0; 4]];
        res.decode(&mut BitReader::new(&packet()), &books(), &mut v, &[false, true], 4)
            .unwrap();
        assert_eq!(v[0], vec![1.0, 2.0, 0.0, 0.0]);
        assert_eq!(v[1], vec![10.0, 20.0, 0.0, 0.0]);
        // All channels do-not-decode: nothing is read.
        let mut v = vec![vec![0.0; 4], vec![0.0; 4]];
        let mut r = BitReader::new(&[0xff]);
        res.decode(&mut r, &books(), &mut v, &[true, true], 4).unwrap();
        assert_eq!(r.bits_left(), 8);
    }

    #[test]
    fn end_of_packet_keeps_partial_data() {
        let res = residue(1);
        let mut v = vec![vec![0.0; 8]];
        // Class 1 and one vector, then the packet ends.
        let mut w = BitWriter::new();
        w.write_code(1, 1);
        w.write_code(3, 2);
        let mut bytes = w.into_bytes();
        bytes.truncate(1);
        res.decode(&mut BitReader::new(&bytes), &books(), &mut v, &[false], 8)
            .unwrap();
        assert_eq!(&v[0][..2], &[3.0, 30.0]);
    }

    #[test]
    fn do_not_decode_skips_channel() {
        let res = residue(1);
        let mut v = vec![vec![0.0; 8], vec![0.0; 8]];
        res.decode(&mut BitReader::new(&packet()), &books(), &mut v, &[true, false], 8)
            .unwrap();
        assert_eq!(v[0], vec![0.0; 8]);
        assert_eq!(v[1], vec![1.0, 10.0, 2.0, 20.0, 0.0, 0.0, 0.0, 0.0]);
    }
}
