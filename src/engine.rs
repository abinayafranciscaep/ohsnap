//! The filesystem engine: everything a FUSE filesystem needs, as a plain
//! thread-safe Rust API. The FUSE adapter (`fuse.rs`) and the CLI are both
//! thin layers over this, and all the tests drive it directly.
//!
//! ## Locking strategy
//! ```text
//!   per-file Mutex<OpenFile>   (one per open inode: write buffer)
//!        └── may then take ──> inner: RwLock<Inner>  (inode table + WAL)
//!   gc_guard: RwLock<()>       read-held by writers from "put chunks" to
//!                              "commit op"; write-held by gc
//! ```
//! * Lock order is always *file -> inner*, never the reverse, so no deadlock.
//! * Expensive work (chunking, hashing, writing chunk files) happens while
//!   holding only the per-file lock, so different files are written fully
//!   in parallel. The global `inner` write lock is held only for the short
//!   "append to WAL + apply" step.
//! * Readers (`lookup`, `getattr`, `readdir`, `read`) take `inner` as a
//!   *read* lock just long enough to copy out what they need; chunk data is
//!   fetched afterwards with no global lock held.
//! * `gc_guard` closes a subtle race: a writer stores a new chunk, and
//!   before it commits the op that references it, gc sees the chunk as
//!   unreferenced and deletes it.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, RwLockWriteGuard};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::chunker::{chunks, ChunkerConfig};
use crate::error::{Error, Result};
use crate::fault;
use crate::format::{self, Header, State, CURRENT_VERSION};
use crate::hash::ChunkId;
use crate::merkle::{self, Change, VerifyReport};
use crate::meta::{ChunkRef, FileType, Ino, Kind, MetaState, Op, Snapshot, ROOT};
use crate::store::{ChunkStore, Layout};
use crate::wal::Wal;

pub const CKPT_FILE: &str = "meta.ckpt";
pub const LOCK_FILE: &str = "LOCK";
const CKPT_MAGIC: &[u8; 8] = b"OHSNAPCK";
/// Files are buffered in memory while open; refuse absurd sizes.
pub const MAX_FILE_SIZE: u64 = 4 << 30;

#[derive(Debug, Clone)]
pub struct Options {
    /// fsync chunks, WAL records and checkpoints. Turn off only for benchmarks.
    pub fsync: bool,
    pub cache_bytes: usize,
    /// Write a checkpoint (and truncate the WAL) after this many ops.
    pub checkpoint_every: u64,
    pub chunker: ChunkerConfig,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            fsync: true,
            cache_bytes: 64 << 20,
            checkpoint_every: 1000,
            chunker: ChunkerConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attr {
    pub ino: Ino,
    pub ftype: FileType,
    pub size: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryReport {
    /// WAL records re-applied on top of the checkpoint.
    pub replayed: u64,
    /// Bytes of torn/corrupt WAL tail that were discarded.
    pub torn_bytes: u64,
}

#[derive(Debug, Default)]
pub struct Metrics {
    pub bytes_written: AtomicU64,
    pub write_nanos: AtomicU64,
    pub bytes_read: AtomicU64,
    pub read_nanos: AtomicU64,
    pub ops_committed: AtomicU64,
    pub checkpoints: AtomicU64,
}

struct Inner {
    state: MetaState,
    wal: Wal,
    ops_since_ckpt: u64,
}

#[derive(Default)]
struct OpenFile {
    /// Whole-file contents, loaded on first write.
    buf: Option<Vec<u8>>,
    dirty: bool,
    handles: u32,
}

pub struct Engine {
    root: PathBuf,
    store: Arc<ChunkStore>,
    inner: RwLock<Inner>,
    files: Mutex<HashMap<Ino, Arc<Mutex<OpenFile>>>>,
    gc_guard: RwLock<()>,
    opts: Options,
    pub metrics: Metrics,
    recovery: RecoveryReport,
    crashed: AtomicBool,
    _lock: File,
}

pub fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// Take the exclusive store lock, so two processes can never open the
/// same store at once (e.g. a mount and a `gc`).
pub fn lock_store(root: &Path) -> Result<File> {
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join(LOCK_FILE))?;
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(fs::TryLockError::WouldBlock) => Err(Error::Busy(format!(
            "store {} is in use by another process (is it mounted?)",
            root.display()
        ))),
        Err(fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

// ---- checkpoint file -------------------------------------------------------
//
//   magic "OHSNAPCK" | version u32 = 1 | crc32(body) u32 | len u64 | body
//
// Written to a temp file, fsynced, renamed over the old one, directory fsynced.

fn encode_checkpoint(state: &MetaState) -> Vec<u8> {
    let body = state.encode();
    let mut out = Vec::with_capacity(body.len() + 24);
    out.extend_from_slice(CKPT_MAGIC);
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&crc32fast::hash(&body).to_le_bytes());
    out.extend_from_slice(&(body.len() as u64).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

pub fn decode_checkpoint(b: &[u8]) -> Result<MetaState> {
    if b.len() < 24 || &b[0..8] != CKPT_MAGIC {
        return Err(Error::corrupt("checkpoint: bad magic"));
    }
    let ver = u32::from_le_bytes(b[8..12].try_into().unwrap());
    if ver != 1 {
        return Err(Error::corrupt(format!("checkpoint: unknown version {ver}")));
    }
    let crc = u32::from_le_bytes(b[12..16].try_into().unwrap());
    let len = u64::from_le_bytes(b[16..24].try_into().unwrap()) as usize;
    let body = b
        .get(24..24usize.saturating_add(len))
        .ok_or_else(|| Error::corrupt("checkpoint: truncated"))?;
    if crc32fast::hash(body) != crc {
        return Err(Error::corrupt("checkpoint: checksum mismatch"));
    }
    MetaState::decode(body)
}

fn write_checkpoint(root: &Path, state: &MetaState, fsync: bool) -> Result<()> {
    let tmp = root.join(".meta.ckpt.tmp");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(&encode_checkpoint(state))?;
        if fsync {
            f.sync_all()?;
        }
    }
    fault::point("checkpoint_after_tmp");
    fs::rename(&tmp, root.join(CKPT_FILE))?;
    if fsync {
        format::sync_dir(root)?;
    }
    fault::point("checkpoint_after_rename");
    Ok(())
}

/// Load checkpoint + replay WAL. Shared by `Engine::open` and the migrator.
pub(crate) fn load_state(
    root: &Path,
    store: &ChunkStore,
    fsync: bool,
) -> Result<(MetaState, Wal, RecoveryReport)> {
    let mut state = decode_checkpoint(&fs::read(root.join(CKPT_FILE))?)?;
    let (wal, scan) = Wal::open(root, state.lsn, fsync)?;
    let mut rep = RecoveryReport {
        replayed: 0,
        torn_bytes: scan.torn_bytes,
    };
    for (lsn, op) in scan.records {
        if lsn <= state.lsn {
            continue; // already in the checkpoint
        }
        state
            .apply(&op, store)
            .map_err(|e| Error::corrupt(format!("WAL replay failed at lsn {lsn}: {e}")))?;
        state.lsn = lsn;
        rep.replayed += 1;
    }
    Ok((state, wal, rep))
}

impl Engine {
    /// Create a brand-new store at `root` using the given format version.
    pub fn init(root: &Path, version: u32) -> Result<()> {
        if !(format::OLDEST_SUPPORTED..=CURRENT_VERSION).contains(&version) {
            return Err(Error::Format(format!("can't create format v{version}")));
        }
        fs::create_dir_all(root)?;
        if root.join(format::HEADER_FILE).exists() {
            return Err(Error::AlreadyExists(format!(
                "{} is already an OhSnap! store",
                root.display()
            )));
        }
        let _lock = lock_store(root)?;
        let _store = ChunkStore::open(root, Layout::for_version(version)?, 0, true)?;
        let md = fs::metadata(root)?;
        write_checkpoint(root, &MetaState::new(now_ns(), md.uid(), md.gid()), true)?;
        File::create(root.join(crate::wal::WAL_FILE))?.sync_all()?;
        // The header is written last: its presence means "fully initialised".
        Header::new(version).write(root)?;
        Ok(())
    }

    pub fn open(root: &Path, opts: Options) -> Result<Self> {
        let lock = lock_store(root)?;
        let header = Header::read(root)?;
        if let State::Migrating { to } = header.state {
            return Err(Error::Format(format!(
                "an upgrade from v{} to v{to} was interrupted; run `ohsnap migrate {} --to {to}` to finish it",
                header.version,
                root.display()
            )));
        }
        if header.version > CURRENT_VERSION {
            return Err(Error::Format(format!(
                "store uses format v{}, but this build only understands up to v{CURRENT_VERSION}",
                header.version
            )));
        }
        let store = Arc::new(ChunkStore::open(
            root,
            Layout::for_version(header.version)?,
            opts.cache_bytes,
            opts.fsync,
        )?);
        let (state, wal, recovery) = load_state(root, &store, opts.fsync)?;
        let engine = Engine {
            root: root.to_path_buf(),
            store,
            inner: RwLock::new(Inner {
                state,
                wal,
                ops_since_ckpt: 0,
            }),
            files: Mutex::new(HashMap::new()),
            gc_guard: RwLock::new(()),
            opts,
            metrics: Metrics::default(),
            recovery,
            crashed: AtomicBool::new(false),
            _lock: lock,
        };
        if recovery.replayed > 0 || recovery.torn_bytes > 0 {
            engine.checkpoint()?;
        }
        Ok(engine)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn store(&self) -> &ChunkStore {
        &self.store
    }
    pub fn recovery(&self) -> RecoveryReport {
        self.recovery
    }
    pub fn options(&self) -> &Options {
        &self.opts
    }

    /// Drop the engine *without* flushing or checkpointing, as if the
    /// process died. Unflushed writes are lost; committed ops survive via
    /// the WAL. Used by tests.
    pub fn simulate_crash(self) {
        self.crashed.store(true, Ordering::SeqCst);
        drop(self);
    }

    // ---- commit path -------------------------------------------------------

    fn commit_locked(&self, g: &mut Inner, op: Op) -> Result<()> {
        g.state.check(&op)?;
        let lsn = g.wal.append(&op)?;
        // From here on the op is durable. If apply failed now the state
        // would disagree with the log, so `check` above must be complete.
        g.state.apply(&op, &self.store)?;
        g.state.lsn = lsn;
        fault::point("apply_after");
        self.metrics.ops_committed.fetch_add(1, Ordering::Relaxed);
        g.ops_since_ckpt += 1;
        if g.ops_since_ckpt >= self.opts.checkpoint_every {
            self.checkpoint_locked(g)?;
        }
        Ok(())
    }

    fn commit(&self, op: Op) -> Result<()> {
        let mut g = self.inner.write().unwrap();
        self.commit_locked(&mut g, op)
    }

    fn checkpoint_locked(&self, g: &mut Inner) -> Result<()> {
        write_checkpoint(&self.root, &g.state, self.opts.fsync)?;
        fault::point("checkpoint_before_wal_reset");
        g.wal.reset()?;
        g.ops_since_ckpt = 0;
        self.metrics.checkpoints.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Write a checkpoint now and empty the WAL.
    pub fn checkpoint(&self) -> Result<()> {
        let mut g = self.inner.write().unwrap();
        self.checkpoint_locked(&mut g)
    }

    // ---- reading metadata -------------------------------------------------

    fn attr_of(state: &MetaState, ino: Ino) -> Result<Attr> {
        let n = state.get(ino)?;
        let ft = n.file_type();
        Ok(Attr {
            ino,
            ftype: ft,
            size: n.size(),
            mode: n.mode,
            uid: n.uid,
            gid: n.gid,
            nlink: if ft == FileType::Dir {
                2 + state.count_subdirs(ino)
            } else {
                1
            },
            atime: n.atime,
            mtime: n.mtime,
            ctime: n.ctime,
        })
    }

    pub fn getattr(&self, ino: Ino) -> Result<Attr> {
        let mut a = Self::attr_of(&self.inner.read().unwrap().state, ino)?;
        // An open file with unflushed writes reports its buffered size.
        let of = self.files.lock().unwrap().get(&ino).cloned();
        if let Some(of) = of {
            let f = of.lock().unwrap();
            if let (true, Some(b)) = (f.dirty, &f.buf) {
                a.size = b.len() as u64;
            }
        }
        Ok(a)
    }

    pub fn lookup(&self, parent: Ino, name: &str) -> Result<Attr> {
        let ino = self.inner.read().unwrap().state.lookup(parent, name)?;
        self.getattr(ino)
    }

    pub fn readdir(&self, ino: Ino) -> Result<Vec<(String, Ino, FileType)>> {
        let g = self.inner.read().unwrap();
        let es = g.state.entries(ino)?;
        Ok(es
            .iter()
            .map(|(n, i)| {
                (
                    n.clone(),
                    *i,
                    g.state
                        .get(*i)
                        .map(|x| x.file_type())
                        .unwrap_or(FileType::File),
                )
            })
            .collect())
    }

    pub fn parent_of(&self, dir: Ino) -> Result<Ino> {
        self.inner.read().unwrap().state.parent_of(dir)
    }

    pub fn readlink(&self, ino: Ino) -> Result<String> {
        match &self.inner.read().unwrap().state.get(ino)?.kind {
            Kind::Symlink { target } => Ok(target.clone()),
            _ => Err(Error::InvalidArgument("not a symlink".into())),
        }
    }

    // ---- namespace changes ------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn create_node(
        &self,
        parent: Ino,
        name: &str,
        ftype: FileType,
        mode: u32,
        uid: u32,
        gid: u32,
        target: &str,
    ) -> Result<Attr> {
        let mut g = self.inner.write().unwrap();
        let ino = g.state.next_ino;
        let op = Op::Create {
            parent,
            name: name.to_string(),
            ino,
            ftype,
            mode,
            uid,
            gid,
            time: now_ns(),
            target: target.to_string(),
        };
        self.commit_locked(&mut g, op)?;
        Self::attr_of(&g.state, ino)
    }

    pub fn mkdir(&self, parent: Ino, name: &str, mode: u32, uid: u32, gid: u32) -> Result<Attr> {
        self.create_node(parent, name, FileType::Dir, mode, uid, gid, "")
    }

    pub fn create(&self, parent: Ino, name: &str, mode: u32, uid: u32, gid: u32) -> Result<Attr> {
        self.create_node(parent, name, FileType::File, mode, uid, gid, "")
    }

    pub fn symlink(
        &self,
        parent: Ino,
        name: &str,
        target: &str,
        uid: u32,
        gid: u32,
    ) -> Result<Attr> {
        self.create_node(parent, name, FileType::Symlink, 0o777, uid, gid, target)
    }

    pub fn unlink(&self, parent: Ino, name: &str) -> Result<()> {
        let mut g = self.inner.write().unwrap();
        let ino = g.state.lookup(parent, name)?;
        if g.state.get(ino)?.is_dir() {
            return Err(Error::IsADirectory(name.to_string()));
        }
        self.commit_locked(
            &mut g,
            Op::Remove {
                parent,
                name: name.to_string(),
                time: now_ns(),
            },
        )
    }

    pub fn rmdir(&self, parent: Ino, name: &str) -> Result<()> {
        let mut g = self.inner.write().unwrap();
        let ino = g.state.lookup(parent, name)?;
        if !g.state.get(ino)?.is_dir() {
            return Err(Error::NotADirectory(name.to_string()));
        }
        self.commit_locked(
            &mut g,
            Op::Remove {
                parent,
                name: name.to_string(),
                time: now_ns(),
            },
        )
    }

    pub fn rename(
        &self,
        parent: Ino,
        name: &str,
        new_parent: Ino,
        new_name: &str,
        no_replace: bool,
    ) -> Result<()> {
        let mut g = self.inner.write().unwrap();
        if no_replace && g.state.lookup(new_parent, new_name).is_ok() {
            return Err(Error::AlreadyExists(new_name.to_string()));
        }
        let op = Op::Rename {
            parent,
            name: name.to_string(),
            new_parent,
            new_name: new_name.to_string(),
            time: now_ns(),
        };
        self.commit_locked(&mut g, op)
    }

    #[allow(clippy::too_many_arguments)] // mirrors FUSE setattr
    pub fn setattr(
        &self,
        ino: Ino,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<u64>,
        mtime: Option<u64>,
    ) -> Result<Attr> {
        if let Some(sz) = size {
            self.truncate(ino, sz)?;
        }
        if mode.is_some() || uid.is_some() || gid.is_some() || atime.is_some() || mtime.is_some() {
            self.commit(Op::SetAttr {
                ino,
                mode,
                uid,
                gid,
                atime,
                mtime,
                time: now_ns(),
            })?;
        }
        self.getattr(ino)
    }

    // ---- file data ---------------------------------------------------------

    fn file_entry(&self, ino: Ino) -> Arc<Mutex<OpenFile>> {
        self.files.lock().unwrap().entry(ino).or_default().clone()
    }

    fn drop_entry_if_unused(&self, ino: Ino) {
        let mut files = self.files.lock().unwrap();
        if let Some(of) = files.get(&ino) {
            let f = of.lock().unwrap();
            if f.handles == 0 && !f.dirty {
                drop(f);
                files.remove(&ino);
            }
        }
    }

    /// Chunk refs of a file covering `[offset, offset+len)`, found by binary
    /// search on the stored chunk offsets.
    fn chunk_range(&self, ino: Ino, offset: u64, len: u64) -> Result<(u64, Vec<ChunkRef>)> {
        let g = self.inner.read().unwrap();
        match &g.state.get(ino)?.kind {
            Kind::File { size, chunks } => {
                let end = offset.saturating_add(len).min(*size);
                if offset >= end {
                    return Ok((*size, vec![]));
                }
                let start = chunks.partition_point(|c| c.offset + c.len as u64 <= offset);
                let refs = chunks[start..]
                    .iter()
                    .take_while(|c| c.offset < end)
                    .cloned()
                    .collect();
                Ok((*size, refs))
            }
            Kind::Dir { .. } => Err(Error::IsADirectory(format!("inode {ino}"))),
            Kind::Symlink { .. } => Err(Error::InvalidArgument("symlink".into())),
        }
    }

    fn load_whole(&self, ino: Ino) -> Result<Vec<u8>> {
        let (size, refs) = self.chunk_range(ino, 0, u64::MAX)?;
        let mut out = Vec::with_capacity(size as usize);
        for c in refs {
            out.extend_from_slice(&self.store.get(&c.id)?);
        }
        Ok(out)
    }

    fn ensure_loaded(&self, ino: Ino, f: &mut OpenFile) -> Result<()> {
        if f.buf.is_none() {
            f.buf = Some(self.load_whole(ino)?);
        }
        Ok(())
    }

    pub fn open_file(&self, ino: Ino) -> Result<()> {
        self.getattr(ino)?;
        let of = self.file_entry(ino);
        of.lock().unwrap().handles += 1;
        Ok(())
    }

    pub fn release(&self, ino: Ino) -> Result<()> {
        let r = self.flush(ino);
        let of = self.files.lock().unwrap().get(&ino).cloned();
        if let Some(of) = of {
            let mut f = of.lock().unwrap();
            f.handles = f.handles.saturating_sub(1);
            if f.handles == 0 && !f.dirty {
                f.buf = None; // free memory; data is safely in chunks
            }
        }
        self.drop_entry_if_unused(ino);
        r
    }

    pub fn read(&self, ino: Ino, offset: u64, size: u32) -> Result<Vec<u8>> {
        let t = Instant::now();
        let buffered = self.files.lock().unwrap().get(&ino).cloned();
        if let Some(of) = buffered {
            let f = of.lock().unwrap();
            if let Some(b) = &f.buf {
                let s = (offset as usize).min(b.len());
                let e = s.saturating_add(size as usize).min(b.len());
                return Ok(b[s..e].to_vec());
            }
        }
        let (_, refs) = self.chunk_range(ino, offset, size as u64)?;
        let end = refs
            .last()
            .map(|c| c.offset + c.len as u64)
            .unwrap_or(offset)
            .min(offset + size as u64);
        let mut out = Vec::with_capacity(end.saturating_sub(offset) as usize);
        for c in refs {
            let data = self.store.get(&c.id)?;
            let s = offset.saturating_sub(c.offset) as usize;
            let e = ((end - c.offset) as usize).min(data.len());
            out.extend_from_slice(&data[s..e]);
        }
        self.metrics
            .bytes_read
            .fetch_add(out.len() as u64, Ordering::Relaxed);
        self.metrics
            .read_nanos
            .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        Ok(out)
    }

    pub fn write(&self, ino: Ino, offset: u64, data: &[u8]) -> Result<usize> {
        let end = offset
            .checked_add(data.len() as u64)
            .filter(|e| *e <= MAX_FILE_SIZE);
        let Some(end) = end else {
            return Err(Error::InvalidArgument(format!(
                "file would exceed {MAX_FILE_SIZE} bytes"
            )));
        };
        let of = self.file_entry(ino);
        let mut f = of.lock().unwrap();
        self.ensure_loaded(ino, &mut f)?;
        let buf = f.buf.as_mut().unwrap();
        if buf.len() < end as usize {
            buf.resize(end as usize, 0);
        }
        buf[offset as usize..end as usize].copy_from_slice(data);
        f.dirty = true;
        Ok(data.len())
    }

    fn truncate(&self, ino: Ino, size: u64) -> Result<()> {
        if size > MAX_FILE_SIZE {
            return Err(Error::InvalidArgument("size too large".into()));
        }
        let of = self.file_entry(ino);
        {
            let mut f = of.lock().unwrap();
            self.ensure_loaded(ino, &mut f)?;
            f.buf.as_mut().unwrap().resize(size as usize, 0);
            f.dirty = true;
            self.flush_locked(ino, &mut f)?;
        }
        self.drop_entry_if_unused(ino);
        Ok(())
    }

    /// Chunk `data`, store the chunks, return the refs. No global lock held.
    fn store_data(&self, data: &[u8]) -> Result<Vec<ChunkRef>> {
        let mut refs = Vec::new();
        let mut off = 0u64;
        for c in chunks(data, &self.opts.chunker) {
            let (id, _new) = self.store.put(c)?;
            refs.push(ChunkRef {
                id,
                offset: off,
                len: c.len() as u32,
            });
            off += c.len() as u64;
        }
        Ok(refs)
    }

    fn flush_locked(&self, ino: Ino, f: &mut OpenFile) -> Result<()> {
        if !f.dirty {
            return Ok(());
        }
        let t = Instant::now();
        let data = f.buf.as_ref().expect("dirty implies loaded");
        let _gc = self.gc_guard.read().unwrap();
        let refs = self.store_data(data)?;
        let op = Op::SetContent {
            ino,
            size: data.len() as u64,
            chunks: refs,
            time: now_ns(),
        };
        match self.commit(op) {
            Ok(()) => {}
            // The file was unlinked while open: its data has nowhere to go.
            Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        self.metrics
            .bytes_written
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        self.metrics
            .write_nanos
            .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        f.dirty = false;
        Ok(())
    }

    /// Make buffered writes to `ino` durable.
    pub fn flush(&self, ino: Ino) -> Result<()> {
        let Some(of) = self.files.lock().unwrap().get(&ino).cloned() else {
            return Ok(());
        };
        let mut f = of.lock().unwrap();
        self.flush_locked(ino, &mut f)
    }

    pub fn flush_all(&self) -> Result<()> {
        let inos: Vec<Ino> = self.files.lock().unwrap().keys().copied().collect();
        for ino in inos {
            self.flush(ino)?;
        }
        Ok(())
    }

    fn open_handles(&self) -> u32 {
        self.files
            .lock()
            .unwrap()
            .values()
            .map(|f| f.lock().unwrap().handles)
            .sum()
    }

    // ---- path helpers (CLI and tests) -----------------------------------

    pub fn resolve(&self, path: &str) -> Result<Ino> {
        let g = self.inner.read().unwrap();
        let mut ino = ROOT;
        for part in path.split('/').filter(|p| !p.is_empty() && *p != ".") {
            ino = if part == ".." {
                g.state.parent_of(ino)?
            } else {
                g.state.lookup(ino, part)?
            };
        }
        Ok(ino)
    }

    fn split_parent(path: &str) -> Result<(&str, &str)> {
        let p = path.trim_end_matches('/');
        let (dir, name) = p.rsplit_once('/').unwrap_or(("", p));
        if name.is_empty() {
            return Err(Error::InvalidArgument(format!("bad path {path:?}")));
        }
        Ok((dir, name))
    }

    pub fn mkdir_p(&self, path: &str) -> Result<Ino> {
        let mut ino = ROOT;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            ino = match self.lookup(ino, part) {
                Ok(a) if a.ftype == FileType::Dir => a.ino,
                Ok(_) => return Err(Error::NotADirectory(part.to_string())),
                Err(Error::NotFound(_)) => match self.mkdir(ino, part, 0o755, 0, 0) {
                    Ok(a) => a.ino,
                    Err(Error::AlreadyExists(_)) => self.lookup(ino, part)?.ino,
                    Err(e) => return Err(e),
                },
                Err(e) => return Err(e),
            };
        }
        Ok(ino)
    }

    /// Create or replace a whole file (creating parent directories).
    pub fn write_file(&self, path: &str, data: &[u8]) -> Result<Ino> {
        if data.len() as u64 > MAX_FILE_SIZE {
            return Err(Error::InvalidArgument("file too large".into()));
        }
        let (dir, name) = Self::split_parent(path)?;
        let parent = self.mkdir_p(dir)?;
        let ino = match self.lookup(parent, name) {
            Ok(a) if a.ftype == FileType::File => a.ino,
            Ok(a) if a.ftype == FileType::Dir => return Err(Error::IsADirectory(path.to_string())),
            Ok(_) => return Err(Error::InvalidArgument(format!("{path} is a symlink"))),
            Err(Error::NotFound(_)) => match self.create(parent, name, 0o644, 0, 0) {
                Ok(a) => a.ino,
                Err(Error::AlreadyExists(_)) => self.lookup(parent, name)?.ino,
                Err(e) => return Err(e),
            },
            Err(e) => return Err(e),
        };
        let of = self.file_entry(ino);
        {
            let mut f = of.lock().unwrap();
            f.buf = Some(data.to_vec());
            f.dirty = true;
            let r = self.flush_locked(ino, &mut f);
            if f.handles == 0 {
                f.buf = None;
            }
            r?;
        }
        self.drop_entry_if_unused(ino);
        Ok(ino)
    }

    pub fn read_file(&self, path: &str) -> Result<Vec<u8>> {
        let ino = self.resolve(path)?;
        let a = self.getattr(ino)?;
        if a.ftype == FileType::Dir {
            return Err(Error::IsADirectory(path.to_string()));
        }
        if a.ftype == FileType::Symlink {
            return Ok(self.readlink(ino)?.into_bytes());
        }
        let mut out = Vec::with_capacity(a.size as usize);
        while (out.len() as u64) < a.size {
            let part = self.read(
                ino,
                out.len() as u64,
                (1 << 20).min((a.size - out.len() as u64) as u32),
            )?;
            if part.is_empty() {
                break;
            }
            out.extend_from_slice(&part);
        }
        Ok(out)
    }

    pub fn list(&self, path: &str) -> Result<Vec<(String, Attr)>> {
        let ino = self.resolve(path)?;
        self.readdir(ino)?
            .into_iter()
            .map(|(n, i, _)| Ok((n, self.getattr(i)?)))
            .collect()
    }

    pub fn remove_path(&self, path: &str) -> Result<()> {
        let (dir, name) = Self::split_parent(path)?;
        let parent = self.resolve(dir)?;
        match self.lookup(parent, name)?.ftype {
            FileType::Dir => self.rmdir(parent, name),
            _ => self.unlink(parent, name),
        }
    }

    pub fn rename_path(&self, from: &str, to: &str) -> Result<()> {
        let (fd, fname) = Self::split_parent(from)?;
        let (td, tname) = Self::split_parent(to)?;
        let (fp, tp) = (self.resolve(fd)?, self.resolve(td)?);
        self.rename(fp, fname, tp, tname, false)
    }

    // ---- snapshots ---------------------------------------------------------

    pub fn snapshot_create(&self, name: &str) -> Result<Snapshot> {
        self.flush_all()?;
        let _gc = self.gc_guard.read().unwrap();
        let mut g = self.inner.write().unwrap();
        crate::meta::validate_name(name)?;
        if g.state.snapshots.contains_key(name) {
            return Err(Error::AlreadyExists(format!("snapshot {name}")));
        }
        let (root, st) = merkle::build(&g.state, &self.store)?;
        let snap = Snapshot {
            name: name.to_string(),
            root,
            created: now_ns(),
            files: st.files,
            logical_bytes: st.logical_bytes,
        };
        self.commit_locked(&mut g, Op::SnapshotCreate(snap.clone()))?;
        Ok(snap)
    }

    pub fn snapshot_list(&self) -> Vec<Snapshot> {
        let mut v: Vec<_> = self
            .inner
            .read()
            .unwrap()
            .state
            .snapshots
            .values()
            .cloned()
            .collect();
        v.sort_by_key(|s| s.created);
        v
    }

    pub fn snapshot_delete(&self, name: &str) -> Result<()> {
        self.commit(Op::SnapshotDelete {
            name: name.to_string(),
        })
    }

    /// Resolve a snapshot name to its Merkle root. `HEAD` means "the live
    /// filesystem right now".
    pub fn tree_root(&self, name: &str) -> Result<ChunkId> {
        if name == "HEAD" {
            self.flush_all()?;
            let _gc = self.gc_guard.read().unwrap();
            let g = self.inner.read().unwrap();
            return Ok(merkle::build(&g.state, &self.store)?.0);
        }
        self.inner
            .read()
            .unwrap()
            .state
            .snapshots
            .get(name)
            .map(|s| s.root)
            .ok_or_else(|| Error::NotFound(format!("snapshot {name}")))
    }

    pub fn snapshot_diff(&self, a: &str, b: &str) -> Result<Vec<Change>> {
        let (ra, rb) = (self.tree_root(a)?, self.tree_root(b)?);
        merkle::diff(&self.store, &ra, &rb)
    }

    pub fn snapshot_restore(&self, name: &str) -> Result<()> {
        self.flush_all()?;
        if self.open_handles() > 0 {
            return Err(Error::Busy(
                "files are open; close them before restoring".into(),
            ));
        }
        let root = self.tree_root(name)?;
        // Make sure the whole tree is readable *before* committing to it.
        let report = merkle::verify(&self.store, &root);
        if !report.errors.is_empty() {
            return Err(Error::corrupt(format!(
                "snapshot {name} is damaged: {}",
                report.errors[0]
            )));
        }
        self.commit(Op::Restore {
            root,
            time: now_ns(),
        })?;
        self.files.lock().unwrap().clear();
        Ok(())
    }

    pub fn snapshot_verify(&self, name: &str) -> Result<VerifyReport> {
        let root = self.tree_root(name)?;
        Ok(merkle::verify(&self.store, &root))
    }

    pub fn snapshot_read(&self, name: &str, path: &str) -> Result<Vec<u8>> {
        let root = self.tree_root(name)?;
        merkle::read_file(&self.store, &root, path)
    }

    // ---- integrity and space -------------------------------------------

    fn referenced(&self, state: &MetaState, errors: &mut Vec<String>) -> HashSet<ChunkId> {
        let mut set = HashSet::new();
        for n in state.inodes.values() {
            if let Kind::File { chunks, .. } = &n.kind {
                set.extend(chunks.iter().map(|c| c.id));
            }
        }
        for s in state.snapshots.values() {
            if let Err(e) = merkle::mark_reachable(&self.store, &s.root, &mut set) {
                errors.push(format!("snapshot {}: {e}", s.name));
            }
        }
        set
    }

    /// Re-hash every chunk on disk and cross-check against the metadata.
    pub fn scrub(&self) -> Result<ScrubReport> {
        self.flush_all()?;
        let _gc = self.gc_guard.write().unwrap();
        let g = self.inner.read().unwrap();
        let mut r = ScrubReport {
            fsck: g.state.fsck(),
            ..Default::default()
        };
        let mut present = HashSet::new();
        for item in self.store.list()? {
            match item {
                Ok((id, _)) => {
                    r.chunks_checked += 1;
                    match self.store.read_verified(&id) {
                        Ok(b) => r.bytes_checked += b.len() as u64,
                        Err(e) => r.corrupt.push(e.to_string()),
                    }
                    present.insert(id);
                }
                Err(path) => r.stray_files.push(path.display().to_string()),
            }
        }
        let mut errs = Vec::new();
        let referenced = self.referenced(&g.state, &mut errs);
        r.corrupt.extend(errs);
        for id in &referenced {
            if !present.contains(id) {
                r.missing.push(id.to_hex());
            }
        }
        r.unreferenced = present.difference(&referenced).count() as u64;
        Ok(r)
    }

    /// Delete chunks nothing refers to (orphans from crashes, deleted files,
    /// deleted snapshots). Refuses to run if any snapshot can't be read,
    /// because then we can't be sure what is still referenced.
    pub fn gc(&self) -> Result<GcReport> {
        self.flush_all()?;
        let _gc = self.gc_guard.write().unwrap();
        let mut g: RwLockWriteGuard<'_, Inner> = self.inner.write().unwrap();
        self.checkpoint_locked(&mut g)?;
        let mut errs = Vec::new();
        let referenced = self.referenced(&g.state, &mut errs);
        if !errs.is_empty() {
            return Err(Error::corrupt(format!(
                "gc aborted, metadata unreadable: {}",
                errs.join("; ")
            )));
        }
        let mut rep = GcReport::default();
        for (id, _) in self.store.list()?.into_iter().flatten() {
            if !referenced.contains(&id) {
                rep.bytes_freed += self.store.remove(&id)?;
                rep.chunks_removed += 1;
            } else {
                rep.chunks_kept += 1;
            }
        }
        Ok(rep)
    }

    pub fn fsck(&self) -> Vec<String> {
        self.inner.read().unwrap().state.fsck()
    }

    pub fn stats(&self) -> Result<Stats> {
        let g = self.inner.read().unwrap();
        let mut s = Stats::default();
        let mut unique: HashMap<ChunkId, u64> = HashMap::new();
        for n in g.state.inodes.values() {
            match &n.kind {
                Kind::File { size, chunks } => {
                    s.files += 1;
                    s.logical_bytes += size;
                    for c in chunks {
                        unique.insert(c.id, c.len as u64);
                    }
                }
                Kind::Dir { .. } => s.dirs += 1,
                Kind::Symlink { .. } => s.symlinks += 1,
            }
        }
        s.unique_chunks = unique.len() as u64;
        s.unique_bytes = unique.values().sum();
        s.dedup_ratio = if s.unique_bytes == 0 {
            1.0
        } else {
            s.logical_bytes as f64 / s.unique_bytes as f64
        };
        s.snapshots = g.state.snapshots.len() as u64;
        s.wal_bytes = g.wal.len_bytes();
        drop(g);
        for (_, len) in self.store.list()?.into_iter().flatten() {
            s.store_objects += 1;
            s.store_bytes += len;
        }
        let c = self.store.cache();
        s.cache_hits = c.hits();
        s.cache_misses = c.misses();
        s.cache_hit_rate = c.hit_rate();
        let m = &self.metrics;
        let rate = |b: &AtomicU64, n: &AtomicU64| {
            let ns = n.load(Ordering::Relaxed);
            if ns == 0 {
                0.0
            } else {
                b.load(Ordering::Relaxed) as f64 / (ns as f64 / 1e9) / (1024.0 * 1024.0)
            }
        };
        s.write_mib_s = rate(&m.bytes_written, &m.write_nanos);
        s.read_mib_s = rate(&m.bytes_read, &m.read_nanos);
        s.bytes_written = m.bytes_written.load(Ordering::Relaxed);
        s.bytes_read = m.bytes_read.load(Ordering::Relaxed);
        s.new_chunks = self.store.stats.new_chunks.load(Ordering::Relaxed);
        s.deduped_chunks = self.store.stats.dedup_chunks.load(Ordering::Relaxed);
        Ok(s)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if self.crashed.load(Ordering::SeqCst) {
            return;
        }
        let _ = self.flush_all();
        let _ = self.checkpoint();
    }
}

#[derive(Debug, Default, Clone)]
pub struct ScrubReport {
    pub chunks_checked: u64,
    pub bytes_checked: u64,
    pub corrupt: Vec<String>,
    pub missing: Vec<String>,
    pub stray_files: Vec<String>,
    pub unreferenced: u64,
    pub fsck: Vec<String>,
}

impl ScrubReport {
    pub fn is_clean(&self) -> bool {
        self.corrupt.is_empty() && self.missing.is_empty() && self.fsck.is_empty()
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct GcReport {
    pub chunks_removed: u64,
    pub chunks_kept: u64,
    pub bytes_freed: u64,
}

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub snapshots: u64,
    /// Sum of live file sizes.
    pub logical_bytes: u64,
    /// Distinct chunks referenced by live files, and their total size.
    pub unique_chunks: u64,
    pub unique_bytes: u64,
    /// logical_bytes / unique_bytes (2.0 = every byte stored once, used twice)
    pub dedup_ratio: f64,
    /// Everything on disk in chunks/ (live + snapshot-only + tree nodes + garbage).
    pub store_objects: u64,
    pub store_bytes: u64,
    pub wal_bytes: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub cache_hit_rate: f64,
    pub bytes_written: u64,
    pub bytes_read: u64,
    pub write_mib_s: f64,
    pub read_mib_s: f64,
    pub new_chunks: u64,
    pub deduped_chunks: u64,
}
