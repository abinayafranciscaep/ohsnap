//! The content-addressed chunk store.
//!
//! Every blob (a file chunk, or a snapshot tree node) is stored in a file
//! named after the BLAKE3 hash of its contents:
//!
//! ```text
//! v1 (flat):     chunks/3f9a0c...e1      (one big directory)
//! v2 (fan-out):  chunks/3f/9a0c...e1     (256 sub-directories)
//! ```
//!
//! Properties this gives us for free:
//! * **Dedup**: writing bytes that already exist is a no-op.
//! * **Immutability**: a chunk file never changes after it is written, so
//!   readers never need a lock and snapshots can share chunks safely.
//! * **Integrity**: on every read we re-hash and compare with the file name.
//!
//! Writes are crash-safe: write to `tmp/`, fsync, rename into place, fsync
//! the directory. Two threads writing the same chunk at once is harmless:
//! both renames install identical bytes.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::cache::ShardedLru;
use crate::error::{Error, Result};
use crate::fault;
use crate::format::sync_dir;
use crate::hash::ChunkId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Format v1: all chunks in one directory.
    Flat,
    /// Format v2: 256 fan-out directories keyed by the first hash byte.
    FanOut,
}

impl Layout {
    pub fn for_version(v: u32) -> Result<Self> {
        match v {
            1 => Ok(Layout::Flat),
            2 => Ok(Layout::FanOut),
            v => Err(Error::Format(format!("unsupported format version {v}"))),
        }
    }

    pub fn path(&self, chunks_dir: &Path, id: &ChunkId) -> PathBuf {
        let hex = id.to_hex();
        match self {
            Layout::Flat => chunks_dir.join(hex),
            Layout::FanOut => chunks_dir.join(&hex[..2]).join(&hex[2..]),
        }
    }
}

#[derive(Default, Debug)]
pub struct StoreStats {
    pub new_chunks: AtomicU64,
    pub new_bytes: AtomicU64,
    pub dedup_chunks: AtomicU64,
    pub dedup_bytes: AtomicU64,
    pub read_bytes: AtomicU64,
    pub verify_failures: AtomicU64,
}

pub struct ChunkStore {
    root: PathBuf,
    chunks_dir: PathBuf,
    tmp_dir: PathBuf,
    layout: Layout,
    fsync: bool,
    cache: ShardedLru,
    pub stats: StoreStats,
    tmp_counter: AtomicU64,
}

impl ChunkStore {
    pub fn open(root: &Path, layout: Layout, cache_bytes: usize, fsync: bool) -> Result<Self> {
        let chunks_dir = root.join("chunks");
        let tmp_dir = root.join("tmp");
        fs::create_dir_all(&chunks_dir)?;
        fs::create_dir_all(&tmp_dir)?;
        // Leftover temp files are from writes that crashed before rename.
        // They were never referenced by anything, so deleting them is safe.
        for e in fs::read_dir(&tmp_dir)? {
            let _ = fs::remove_file(e?.path());
        }
        Ok(Self {
            root: root.to_path_buf(),
            chunks_dir,
            tmp_dir,
            layout,
            fsync,
            cache: ShardedLru::new(cache_bytes),
            stats: StoreStats::default(),
            tmp_counter: AtomicU64::new(0),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn layout(&self) -> Layout {
        self.layout
    }
    pub fn cache(&self) -> &ShardedLru {
        &self.cache
    }

    pub fn path_of(&self, id: &ChunkId) -> PathBuf {
        self.layout.path(&self.chunks_dir, id)
    }

    pub fn contains(&self, id: &ChunkId) -> bool {
        self.path_of(id).exists()
    }

    /// Store `data`; returns its id and whether it was new (false = deduped).
    pub fn put(&self, data: &[u8]) -> Result<(ChunkId, bool)> {
        let id = ChunkId::of(data);
        let path = self.path_of(&id);
        if path.exists() {
            self.stats.dedup_chunks.fetch_add(1, Ordering::Relaxed);
            self.stats
                .dedup_bytes
                .fetch_add(data.len() as u64, Ordering::Relaxed);
            return Ok((id, false));
        }
        let n = self.tmp_counter.fetch_add(1, Ordering::Relaxed);
        let tmp = self
            .tmp_dir
            .join(format!("{}.{}.{}", id.short(), std::process::id(), n));
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(data)?;
            if self.fsync {
                f.sync_all()?;
            }
        }
        fault::point("chunk_after_tmp_write");
        let parent = path.parent().expect("chunk path has parent").to_path_buf();
        if self.layout == Layout::FanOut {
            match fs::create_dir(&parent) {
                Ok(()) => {
                    if self.fsync {
                        sync_dir(&self.chunks_dir)?;
                    }
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        fs::rename(&tmp, &path)?;
        if self.fsync {
            sync_dir(&parent)?;
        }
        fault::point("chunk_after_rename");
        self.stats.new_chunks.fetch_add(1, Ordering::Relaxed);
        self.stats
            .new_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        Ok((id, true))
    }

    /// Read a chunk, verifying its hash. Uses the LRU cache.
    pub fn get(&self, id: &ChunkId) -> Result<Arc<Vec<u8>>> {
        if let Some(d) = self.cache.get(id) {
            self.stats
                .read_bytes
                .fetch_add(d.len() as u64, Ordering::Relaxed);
            return Ok(d);
        }
        let data = self.read_verified(id)?;
        let data = Arc::new(data);
        self.cache.insert(*id, data.clone());
        self.stats
            .read_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        Ok(data)
    }

    /// Read straight from disk (bypassing the cache) and verify.
    pub fn read_verified(&self, id: &ChunkId) -> Result<Vec<u8>> {
        let path = self.path_of(id);
        let data = fs::read(&path).map_err(|e| match e.kind() {
            ErrorKind::NotFound => Error::corrupt(format!("missing chunk {}", id.short())),
            _ => Error::Io(e),
        })?;
        let actual = ChunkId::of(&data);
        if actual != *id {
            self.stats.verify_failures.fetch_add(1, Ordering::Relaxed);
            return Err(Error::corrupt(format!(
                "chunk {} fails hash check (content hashes to {})",
                id.short(),
                actual.short()
            )));
        }
        Ok(data)
    }

    pub fn remove(&self, id: &ChunkId) -> Result<u64> {
        let p = self.path_of(id);
        let len = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
        self.cache.remove(id);
        match fs::remove_file(&p) {
            Ok(()) => Ok(len),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(0),
            Err(e) => Err(e.into()),
        }
    }

    /// Every chunk file on disk as (id, size). Files whose names are not valid
    /// ids are reported as `Err(path)` so scrub can flag them.
    pub fn list(&self) -> Result<Vec<std::result::Result<(ChunkId, u64), PathBuf>>> {
        list_chunks(&self.chunks_dir, self.layout)
    }

    pub fn evict_cache(&self, id: &ChunkId) {
        self.cache.remove(id);
    }
}

pub fn list_chunks(
    chunks_dir: &Path,
    layout: Layout,
) -> Result<Vec<std::result::Result<(ChunkId, u64), PathBuf>>> {
    let mut out = Vec::new();
    let mut push = |path: PathBuf, name: String, len: u64| match ChunkId::from_hex(&name) {
        Some(id) => out.push(Ok((id, len))),
        None => out.push(Err(path)),
    };
    for e in fs::read_dir(chunks_dir)? {
        let e = e?;
        let ft = e.file_type()?;
        let name = e.file_name().to_string_lossy().to_string();
        match layout {
            Layout::Flat => {
                if ft.is_file() {
                    push(e.path(), name, e.metadata()?.len());
                }
            }
            Layout::FanOut => {
                if ft.is_dir() && name.len() == 2 {
                    for f in fs::read_dir(e.path())? {
                        let f = f?;
                        let rest = f.file_name().to_string_lossy().to_string();
                        push(f.path(), format!("{name}{rest}"), f.metadata()?.len());
                    }
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_get_dedup_and_tamper() {
        let dir = tempfile::tempdir().unwrap();
        let s = ChunkStore::open(dir.path(), Layout::FanOut, 1 << 20, false).unwrap();
        let (a, new_a) = s.put(b"hello").unwrap();
        let (b, new_b) = s.put(b"hello").unwrap();
        assert_eq!(a, b);
        assert!(new_a && !new_b);
        assert_eq!(&**s.get(&a).unwrap(), b"hello");

        // Tamper with the file on disk; a cold read must notice.
        std::fs::write(s.path_of(&a), b"HELLO").unwrap();
        s.evict_cache(&a);
        assert!(matches!(s.get(&a), Err(Error::Corrupt(_))));
    }

    #[test]
    fn list_both_layouts() {
        for layout in [Layout::Flat, Layout::FanOut] {
            let dir = tempfile::tempdir().unwrap();
            let s = ChunkStore::open(dir.path(), layout, 0, false).unwrap();
            s.put(b"a").unwrap();
            s.put(b"b").unwrap();
            assert_eq!(s.list().unwrap().len(), 2);
        }
    }
}
