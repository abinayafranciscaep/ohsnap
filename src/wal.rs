//! The write-ahead log (WAL).
//!
//! ## Protocol
//! 1. Make sure every chunk the op refers to is durable (chunks are fsynced
//!    by the store *before* the op is created).
//! 2. Append the op to `wal.log` and fsync. **This is the commit point.**
//! 3. Apply the op to the in-memory state.
//! 4. Every N ops, write a checkpoint (full metadata snapshot, atomically
//!    renamed into place) and then truncate the log.
//!
//! If we crash before (2) completes, the op never happened. If we crash
//! after (2), recovery replays it. Nothing in between can be observed.
//!
//! ## Record framing
//! ```text
//! +-------------+-------------+-----------+------------------+
//! | len: u32 LE | crc: u32 LE | lsn: u64  | payload (len B)  |
//! +-------------+-------------+-----------+------------------+
//! crc = crc32(len || lsn || payload)
//! ```
//! A crash in the middle of an append leaves a *torn* record at the end of
//! the file: too short, or with a bad CRC. Recovery reads records until the
//! first bad one and truncates the file there. Because we fsync after every
//! append, only the *last* record can ever be torn.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::fault;
use crate::meta::Op;

pub const WAL_FILE: &str = "wal.log";
const FRAME: usize = 16;

pub struct Wal {
    file: File,
    path: PathBuf,
    len: u64,
    next_lsn: u64,
    fsync: bool,
}

/// What recovery found in the log.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WalScan {
    pub records: Vec<(u64, Op)>,
    /// Bytes after the last good record (a torn or corrupt tail).
    pub torn_bytes: u64,
}

/// Parse as many good records as possible from the start of `buf`.
/// Returns the records and the byte length of the good prefix.
/// Never panics, whatever `buf` contains (fuzzed).
pub fn scan(buf: &[u8]) -> (Vec<(u64, Op)>, usize) {
    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut last_lsn = 0u64;
    while buf.len() - pos >= FRAME {
        let len = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
        let crc = u32::from_le_bytes(buf[pos + 4..pos + 8].try_into().unwrap());
        let lsn_bytes = &buf[pos + 8..pos + 16];
        let lsn = u64::from_le_bytes(lsn_bytes.try_into().unwrap());
        if len > crate::codec::MAX_LEN || buf.len() - pos - FRAME < len {
            break;
        }
        let payload = &buf[pos + FRAME..pos + FRAME + len];
        let mut h = crc32fast::Hasher::new();
        h.update(&buf[pos..pos + 4]);
        h.update(lsn_bytes);
        h.update(payload);
        if h.finalize() != crc || lsn <= last_lsn {
            break;
        }
        let Ok(op) = Op::decode(payload) else { break };
        out.push((lsn, op));
        last_lsn = lsn;
        pos += FRAME + len;
    }
    (out, pos)
}

pub fn frame(lsn: u64, payload: &[u8]) -> Vec<u8> {
    let len = (payload.len() as u32).to_le_bytes();
    let lsn_b = lsn.to_le_bytes();
    let mut h = crc32fast::Hasher::new();
    h.update(&len);
    h.update(&lsn_b);
    h.update(payload);
    let mut rec = Vec::with_capacity(FRAME + payload.len());
    rec.extend_from_slice(&len);
    rec.extend_from_slice(&h.finalize().to_le_bytes());
    rec.extend_from_slice(&lsn_b);
    rec.extend_from_slice(payload);
    rec
}

impl Wal {
    /// Open (or create) the log, returning every intact record. A torn tail
    /// is cut off so new appends start on a clean boundary.
    pub fn open(dir: &Path, next_lsn_floor: u64, fsync: bool) -> Result<(Self, WalScan)> {
        let path = dir.join(WAL_FILE);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        let buf = std::fs::read(&path)?;
        let (records, good) = scan(&buf);
        let torn = (buf.len() - good) as u64;
        if torn > 0 {
            file.set_len(good as u64)?;
            file.sync_all()?;
        }
        let last = records.last().map(|(l, _)| *l).unwrap_or(0);
        let wal = Wal {
            file,
            path,
            len: good as u64,
            next_lsn: last.max(next_lsn_floor) + 1,
            fsync,
        };
        Ok((
            wal,
            WalScan {
                records,
                torn_bytes: torn,
            },
        ))
    }

    /// Durably append one op. Returns its LSN.
    pub fn append(&mut self, op: &Op) -> Result<u64> {
        fault::point("wal_before_append");
        let lsn = self.next_lsn;
        let rec = frame(lsn, &op.encode());
        if fault::armed("wal_torn_write") {
            // Simulate power loss halfway through the write.
            let half = &rec[..rec.len() / 2];
            self.file.write_all_at(half, self.len)?;
            self.file.sync_all()?;
            fault::crash("wal_torn_write");
        }
        self.file.write_all_at(&rec, self.len)?;
        if self.fsync {
            self.file.sync_data()?;
        }
        self.len += rec.len() as u64;
        self.next_lsn += 1;
        fault::point("wal_after_append");
        Ok(lsn)
    }

    /// Drop all records (called right after a checkpoint made them redundant).
    pub fn reset(&mut self) -> Result<()> {
        self.file.set_len(0)?;
        self.file.sync_all()?;
        self.len = 0;
        Ok(())
    }

    pub fn len_bytes(&self) -> u64 {
        self.len
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn next_lsn(&self) -> u64 {
        self.next_lsn
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(i: u64) -> Op {
        Op::SnapshotDelete {
            name: format!("s{i}"),
        }
    }

    #[test]
    fn append_and_reopen() {
        let d = tempfile::tempdir().unwrap();
        {
            let (mut w, scan) = Wal::open(d.path(), 0, true).unwrap();
            assert!(scan.records.is_empty());
            for i in 0..5 {
                assert_eq!(w.append(&op(i)).unwrap(), i + 1);
            }
        }
        let (w, scan) = Wal::open(d.path(), 0, true).unwrap();
        assert_eq!(scan.records.len(), 5);
        assert_eq!(scan.records[4], (5, op(4)));
        assert_eq!(w.next_lsn(), 6);
    }

    #[test]
    fn torn_tail_is_truncated() {
        let d = tempfile::tempdir().unwrap();
        {
            let (mut w, _) = Wal::open(d.path(), 0, true).unwrap();
            w.append(&op(1)).unwrap();
            w.append(&op(2)).unwrap();
        }
        let p = d.path().join(WAL_FILE);
        let mut bytes = std::fs::read(&p).unwrap();
        bytes.truncate(bytes.len() - 3);
        std::fs::write(&p, &bytes).unwrap();
        let (mut w, scan) = Wal::open(d.path(), 0, true).unwrap();
        assert_eq!(scan.records.len(), 1);
        assert!(scan.torn_bytes > 0);
        // New appends continue cleanly after the good prefix.
        w.append(&op(3)).unwrap();
        drop(w);
        let (_, scan) = Wal::open(d.path(), 0, true).unwrap();
        assert_eq!(scan.records.len(), 2);
        assert_eq!(scan.torn_bytes, 0);
    }
}
