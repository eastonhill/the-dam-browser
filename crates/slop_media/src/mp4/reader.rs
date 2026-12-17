//! Big-endian byte reading and box framing (ISO/IEC 14496-12 §4.2).
//!
//! Every ISO BMFF structure is a *box*: a 32-bit size, a four-character type,
//! an optional 64-bit "largesize" (when size == 1), an optional 16-byte
//! extended type (when the type is `uuid`), and then the payload. A size of 0
//! means "the box runs to the end of the enclosing container (or file)".
//! "Full boxes" (§4.2.2) start their payload with an 8-bit version and 24-bit
//! flags.

use super::Error;

/// A cursor over a byte slice that never panics: every read checks the
/// remaining length and returns [`Error::Truncated`] naming the structure
/// being read (`ctx`).
pub(super) struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    ctx: &'static str,
}

impl<'a> Reader<'a> {
    pub(super) fn new(data: &'a [u8], ctx: &'static str) -> Self {
        Reader { data, pos: 0, ctx }
    }

    pub(super) fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    pub(super) fn bytes(&mut self, n: usize) -> Result<&'a [u8], Error> {
        if self.remaining() < n {
            return Err(Error::Truncated(self.ctx));
        }
        let out = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    pub(super) fn skip(&mut self, n: usize) -> Result<(), Error> {
        self.bytes(n).map(|_| ())
    }

    pub(super) fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.bytes(1)?[0])
    }

    pub(super) fn u16(&mut self) -> Result<u16, Error> {
        let b = self.bytes(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    pub(super) fn u24(&mut self) -> Result<u32, Error> {
        let b = self.bytes(3)?;
        Ok(u32::from_be_bytes([0, b[0], b[1], b[2]]))
    }

    pub(super) fn u32(&mut self) -> Result<u32, Error> {
        let b = self.bytes(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub(super) fn i32(&mut self) -> Result<i32, Error> {
        Ok(self.u32()? as i32)
    }

    pub(super) fn u64(&mut self) -> Result<u64, Error> {
        let b = self.bytes(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_be_bytes(a))
    }

    pub(super) fn fourcc(&mut self) -> Result<[u8; 4], Error> {
        let b = self.bytes(4)?;
        Ok([b[0], b[1], b[2], b[3]])
    }

    /// Everything not read yet.
    pub(super) fn rest(&mut self) -> &'a [u8] {
        let out = &self.data[self.pos..];
        self.pos = self.data.len();
        out
    }

    /// Reads the version and flags of a FullBox (§4.2.2).
    pub(super) fn full_box(&mut self) -> Result<(u8, u32), Error> {
        let version = self.u8()?;
        let flags = self.u24()?;
        Ok((version, flags))
    }

    /// Checks that `count` entries of `entry_len` bytes each fit in what is
    /// left, so a corrupt count can never make us allocate huge tables.
    pub(super) fn check_entries(&self, count: u32, entry_len: usize) -> Result<(), Error> {
        let need = (count as u64).saturating_mul(entry_len as u64);
        if need > self.remaining() as u64 {
            return Err(Error::Truncated(self.ctx));
        }
        Ok(())
    }
}

/// A parsed box header.
#[derive(Debug, Clone, Copy)]
pub(super) struct BoxHeader {
    pub kind: [u8; 4],
    /// Bytes taken by size, type, largesize and extended type.
    pub header_len: usize,
    /// Total size including the header; `None` when the box extends to the
    /// end of its container (size field 0).
    pub size: Option<u64>,
}

/// Parses a box header at the start of `data`. Returns `Ok(None)` when more
/// bytes are needed to see the whole header.
pub(super) fn read_header(data: &[u8]) -> Result<Option<BoxHeader>, Error> {
    if data.len() < 8 {
        return Ok(None);
    }
    let size32 = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    let kind = [data[4], data[5], data[6], data[7]];
    let mut header_len = 8usize;
    let size = match size32 {
        0 => None,
        1 => {
            if data.len() < 16 {
                return Ok(None);
            }
            let mut a = [0u8; 8];
            a.copy_from_slice(&data[8..16]);
            header_len = 16;
            Some(u64::from_be_bytes(a))
        }
        s => Some(s as u64),
    };
    if &kind == b"uuid" {
        header_len += 16;
        if data.len() < header_len {
            return Ok(None);
        }
    }
    if let Some(s) = size
        && s < header_len as u64
    {
        return Err(Error::Invalid("box size smaller than its header"));
    }
    Ok(Some(BoxHeader { kind, header_len, size }))
}

/// Iterates over the child boxes of a fully available container payload,
/// yielding `(type, payload)`. Fewer than 8 trailing bytes are ignored: some
/// writers pad containers (e.g. a 32-bit zero terminator after `udta`).
pub(super) struct Children<'a> {
    data: &'a [u8],
}

pub(super) fn children(data: &[u8]) -> Children<'_> {
    Children { data }
}

impl<'a> Iterator for Children<'a> {
    type Item = Result<([u8; 4], &'a [u8]), Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.data.len() < 8 {
            return None;
        }
        let header = match read_header(self.data) {
            Ok(Some(h)) => h,
            Ok(None) => {
                self.data = &[];
                return Some(Err(Error::Truncated("child box header")));
            }
            Err(e) => {
                self.data = &[];
                return Some(Err(e));
            }
        };
        let total = match header.size {
            None => self.data.len(),
            Some(s) if s > self.data.len() as u64 => {
                self.data = &[];
                return Some(Err(Error::Truncated("child box")));
            }
            Some(s) => s as usize,
        };
        let payload = &self.data[header.header_len..total];
        self.data = &self.data[total..];
        Some(Ok((header.kind, payload)))
    }
}
