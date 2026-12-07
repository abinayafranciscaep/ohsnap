//! The store header: the first thing read, the last thing written.
//!
//! ```text
//! offset size field
//! 0      8    magic    = b"OHSNAPFS"
//! 8      4    version  (u32 LE)   1 = flat chunk dir, 2 = fan-out chunk dirs
//! 12     4    state    (u32 LE)   0 = clean, 1 = migrating
//! 16     4    target   (u32 LE)   version we are migrating to (0 if clean)
//! 20     4    crc32 of bytes 0..20
//! ```
//!
//! The header is replaced atomically (write temp file, fsync, rename, fsync
//! directory), so a reader always sees either the old or the new header,
//! never a mix.

use std::fs;
use std::io::Write;
use std::path::Path;

use crate::error::{Error, Result};

pub const MAGIC: &[u8; 8] = b"OHSNAPFS";
pub const HEADER_FILE: &str = "HEADER";
pub const HEADER_LEN: usize = 24;

/// The newest format this build writes.
pub const CURRENT_VERSION: u32 = 2;
/// The oldest format this build can open (directly or via migration).
pub const OLDEST_SUPPORTED: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Clean,
    Migrating { to: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub version: u32,
    pub state: State,
}

impl Header {
    pub fn new(version: u32) -> Self {
        Self {
            version,
            state: State::Clean,
        }
    }

    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[0..8].copy_from_slice(MAGIC);
        b[8..12].copy_from_slice(&self.version.to_le_bytes());
        let (state, to) = match self.state {
            State::Clean => (0u32, 0u32),
            State::Migrating { to } => (1, to),
        };
        b[12..16].copy_from_slice(&state.to_le_bytes());
        b[16..20].copy_from_slice(&to.to_le_bytes());
        let crc = crc32fast::hash(&b[0..20]);
        b[20..24].copy_from_slice(&crc.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        if b.len() != HEADER_LEN {
            return Err(Error::Format(format!(
                "header is {} bytes, expected {HEADER_LEN}",
                b.len()
            )));
        }
        if &b[0..8] != MAGIC {
            return Err(Error::Format("not an OhSnap! store (bad magic)".into()));
        }
        let crc = u32::from_le_bytes(b[20..24].try_into().unwrap());
        if crc != crc32fast::hash(&b[0..20]) {
            return Err(Error::corrupt("header checksum mismatch"));
        }
        let u = |r: std::ops::Range<usize>| u32::from_le_bytes(b[r].try_into().unwrap());
        let version = u(8..12);
        let state = match u(12..16) {
            0 => State::Clean,
            1 => State::Migrating { to: u(16..20) },
            s => return Err(Error::corrupt(format!("unknown header state {s}"))),
        };
        Ok(Self { version, state })
    }

    pub fn read(root: &Path) -> Result<Self> {
        let p = root.join(HEADER_FILE);
        let b = fs::read(&p).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Error::NotFound(format!(
                "{} (is this an OhSnap! store? run `ohsnap init`)",
                p.display()
            )),
            _ => Error::Io(e),
        })?;
        Self::decode(&b)
    }

    pub fn write(&self, root: &Path) -> Result<()> {
        atomic_write(root, HEADER_FILE, &self.encode())
    }
}

/// Write `name` inside `dir` so that a crash leaves either the old file or
/// the complete new file: temp file + fsync + rename + fsync(dir).
pub fn atomic_write(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let tmp = dir.join(format!(".{name}.tmp"));
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, dir.join(name))?;
    sync_dir(dir)?;
    Ok(())
}

/// fsync a directory so that a rename/create inside it is durable.
pub fn sync_dir(dir: &Path) -> Result<()> {
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_checksum() {
        let h = Header {
            version: 1,
            state: State::Migrating { to: 2 },
        };
        let mut b = h.encode();
        assert_eq!(Header::decode(&b).unwrap(), h);
        b[9] ^= 1;
        assert!(Header::decode(&b).is_err());
    }
}
