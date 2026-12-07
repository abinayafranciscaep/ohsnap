//! A tiny hand-written little-endian binary codec.
//!
//! We deliberately avoid a serialization framework for on-disk structures:
//! the byte layout *is* the file format, so it should be explicit, stable and
//! documented (see `docs/DESIGN.md`). Every decode is bounds-checked and
//! returns `Error::Corrupt` instead of panicking, which the fuzz targets and
//! property tests rely on.

use crate::error::{Error, Result};
use crate::hash::ChunkId;

/// Upper bound for any length prefix, to stop a corrupt length from making us
/// allocate gigabytes.
pub const MAX_LEN: usize = 64 * 1024 * 1024;

#[derive(Default, Debug, Clone)]
pub struct Enc {
    pub buf: Vec<u8>,
}

impl Enc {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.buf.push(v);
        self
    }
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn bool(&mut self, v: bool) -> &mut Self {
        self.u8(v as u8)
    }
    pub fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.u32(v.len() as u32);
        self.buf.extend_from_slice(v);
        self
    }
    pub fn str(&mut self, v: &str) -> &mut Self {
        self.bytes(v.as_bytes())
    }
    pub fn id(&mut self, v: &ChunkId) -> &mut Self {
        self.buf.extend_from_slice(&v.0);
        self
    }
    pub fn opt_u32(&mut self, v: Option<u32>) -> &mut Self {
        match v {
            Some(x) => self.u8(1).u32(x),
            None => self.u8(0),
        }
    }
    pub fn opt_u64(&mut self, v: Option<u64>) -> &mut Self {
        match v {
            Some(x) => self.u8(1).u64(x),
            None => self.u8(0),
        }
    }
    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

pub struct Dec<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Dec<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    pub fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.remaining() < n {
            return Err(Error::corrupt(format!(
                "unexpected end of data: need {n} bytes at offset {}, have {}",
                self.pos,
                self.remaining()
            )));
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn bool(&mut self) -> Result<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            x => Err(Error::corrupt(format!("invalid bool {x}"))),
        }
    }
    pub fn len(&mut self) -> Result<usize> {
        let n = self.u32()? as usize;
        if n > MAX_LEN || n > self.remaining() {
            return Err(Error::corrupt(format!("length prefix {n} too large")));
        }
        Ok(n)
    }
    /// A count of items that each take at least `min_item_size` bytes.
    pub fn count(&mut self, min_item_size: usize) -> Result<usize> {
        let n = self.u32()? as usize;
        if n.saturating_mul(min_item_size.max(1)) > self.remaining() {
            return Err(Error::corrupt(format!("item count {n} too large")));
        }
        Ok(n)
    }
    pub fn bytes(&mut self) -> Result<Vec<u8>> {
        let n = self.len()?;
        Ok(self.take(n)?.to_vec())
    }
    pub fn str(&mut self) -> Result<String> {
        String::from_utf8(self.bytes()?).map_err(|_| Error::corrupt("invalid utf-8 string"))
    }
    pub fn id(&mut self) -> Result<ChunkId> {
        Ok(ChunkId(self.take(32)?.try_into().unwrap()))
    }
    pub fn opt_u32(&mut self) -> Result<Option<u32>> {
        Ok(if self.bool()? {
            Some(self.u32()?)
        } else {
            None
        })
    }
    pub fn opt_u64(&mut self) -> Result<Option<u64>> {
        Ok(if self.bool()? {
            Some(self.u64()?)
        } else {
            None
        })
    }
    pub fn expect_end(&self) -> Result<()> {
        if self.remaining() != 0 {
            return Err(Error::corrupt(format!(
                "{} trailing bytes",
                self.remaining()
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut e = Enc::new();
        e.u8(7)
            .u32(42)
            .u64(u64::MAX)
            .str("héllo")
            .bool(true)
            .opt_u32(None)
            .opt_u64(Some(9));
        let b = e.finish();
        let mut d = Dec::new(&b);
        assert_eq!(d.u8().unwrap(), 7);
        assert_eq!(d.u32().unwrap(), 42);
        assert_eq!(d.u64().unwrap(), u64::MAX);
        assert_eq!(d.str().unwrap(), "héllo");
        assert!(d.bool().unwrap());
        assert_eq!(d.opt_u32().unwrap(), None);
        assert_eq!(d.opt_u64().unwrap(), Some(9));
        d.expect_end().unwrap();
    }

    #[test]
    fn truncated_is_error_not_panic() {
        let mut d = Dec::new(&[1, 2]);
        assert!(d.u32().is_err());
        let mut d = Dec::new(&[255, 255, 255, 255]);
        assert!(d.bytes().is_err());
    }
}
