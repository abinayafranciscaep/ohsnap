//! Metadata: the inode table, and the operations (`Op`) that change it.
//!
//! ## The key idea: deterministic ops
//! Every metadata change is described by an [`Op`] value that contains
//! *everything* needed to apply it: the inode number to allocate, the
//! timestamp, the chunk list. Applying the same sequence of ops to the same
//! starting state always produces the same result. That is what makes the
//! write-ahead log work: after a crash we load the last checkpoint and
//! re-apply the logged ops, and we end up exactly where we were.
//!
//! ## Validate, then mutate
//! [`MetaState::check`] verifies an op is legal *without changing anything*.
//! The engine calls it before writing the op to the log, so the log never
//! contains an op that fails. [`MetaState::apply`] re-checks and then
//! mutates; it never leaves the state half-changed.

use std::collections::BTreeMap;

use crate::codec::{Dec, Enc};
use crate::error::{Error, Result};
use crate::hash::ChunkId;
use crate::store::ChunkStore;

pub type Ino = u64;
pub const ROOT: Ino = 1;
pub const MAX_NAME: usize = 255;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkRef {
    pub id: ChunkId,
    /// Byte offset of this chunk inside the file. Stored so a read at offset
    /// X can binary-search for the right chunk instead of scanning.
    pub offset: u64,
    pub len: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileType {
    File,
    Dir,
    Symlink,
}

impl FileType {
    fn tag(self) -> u8 {
        match self {
            FileType::File => b'F',
            FileType::Dir => b'D',
            FileType::Symlink => b'L',
        }
    }
    fn from_tag(t: u8) -> Result<Self> {
        Ok(match t {
            b'F' => FileType::File,
            b'D' => FileType::Dir,
            b'L' => FileType::Symlink,
            x => return Err(Error::corrupt(format!("bad file type tag {x}"))),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    File {
        size: u64,
        chunks: Vec<ChunkRef>,
    },
    Dir {
        parent: Ino,
        entries: BTreeMap<String, Ino>,
    },
    Symlink {
        target: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inode {
    pub ino: Ino,
    pub kind: Kind,
    /// Permission bits only (e.g. 0o644). The file type lives in `kind`.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    /// Nanoseconds since the Unix epoch.
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
}

impl Inode {
    pub fn file_type(&self) -> FileType {
        match self.kind {
            Kind::File { .. } => FileType::File,
            Kind::Dir { .. } => FileType::Dir,
            Kind::Symlink { .. } => FileType::Symlink,
        }
    }
    pub fn size(&self) -> u64 {
        match &self.kind {
            Kind::File { size, .. } => *size,
            Kind::Dir { entries, .. } => entries.len() as u64,
            Kind::Symlink { target } => target.len() as u64,
        }
    }
    pub fn is_dir(&self) -> bool {
        matches!(self.kind, Kind::Dir { .. })
    }

    pub fn encode(&self, e: &mut Enc) {
        e.u64(self.ino)
            .u8(self.file_type().tag())
            .u32(self.mode)
            .u32(self.uid)
            .u32(self.gid);
        e.u64(self.atime).u64(self.mtime).u64(self.ctime);
        match &self.kind {
            Kind::File { size, chunks } => {
                e.u64(*size).u32(chunks.len() as u32);
                for c in chunks {
                    e.id(&c.id).u64(c.offset).u32(c.len);
                }
            }
            Kind::Dir { parent, entries } => {
                e.u64(*parent).u32(entries.len() as u32);
                for (name, ino) in entries {
                    e.str(name).u64(*ino);
                }
            }
            Kind::Symlink { target } => {
                e.str(target);
            }
        }
    }

    pub fn decode(d: &mut Dec) -> Result<Self> {
        let ino = d.u64()?;
        let ft = FileType::from_tag(d.u8()?)?;
        let (mode, uid, gid) = (d.u32()?, d.u32()?, d.u32()?);
        let (atime, mtime, ctime) = (d.u64()?, d.u64()?, d.u64()?);
        let kind = match ft {
            FileType::File => {
                let size = d.u64()?;
                let n = d.count(44)?;
                let mut chunks = Vec::with_capacity(n);
                for _ in 0..n {
                    chunks.push(ChunkRef {
                        id: d.id()?,
                        offset: d.u64()?,
                        len: d.u32()?,
                    });
                }
                Kind::File { size, chunks }
            }
            FileType::Dir => {
                let parent = d.u64()?;
                let n = d.count(12)?;
                let mut entries = BTreeMap::new();
                for _ in 0..n {
                    let name = d.str()?;
                    entries.insert(name, d.u64()?);
                }
                Kind::Dir { parent, entries }
            }
            FileType::Symlink => Kind::Symlink { target: d.str()? },
        };
        Ok(Inode {
            ino,
            kind,
            mode,
            uid,
            gid,
            atime,
            mtime,
            ctime,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub name: String,
    /// Merkle root: hash of the root directory's tree node.
    pub root: ChunkId,
    pub created: u64,
    pub files: u64,
    pub logical_bytes: u64,
}

impl Snapshot {
    fn encode(&self, e: &mut Enc) {
        e.str(&self.name)
            .id(&self.root)
            .u64(self.created)
            .u64(self.files)
            .u64(self.logical_bytes);
    }
    fn decode(d: &mut Dec) -> Result<Self> {
        Ok(Snapshot {
            name: d.str()?,
            root: d.id()?,
            created: d.u64()?,
            files: d.u64()?,
            logical_bytes: d.u64()?,
        })
    }
}

/// A metadata change. See the module docs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    Create {
        parent: Ino,
        name: String,
        ino: Ino,
        ftype: FileType,
        mode: u32,
        uid: u32,
        gid: u32,
        time: u64,
        /// Only used for symlinks.
        target: String,
    },
    SetContent {
        ino: Ino,
        size: u64,
        chunks: Vec<ChunkRef>,
        time: u64,
    },
    SetAttr {
        ino: Ino,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        atime: Option<u64>,
        mtime: Option<u64>,
        time: u64,
    },
    /// unlink or rmdir
    Remove {
        parent: Ino,
        name: String,
        time: u64,
    },
    Rename {
        parent: Ino,
        name: String,
        new_parent: Ino,
        new_name: String,
        time: u64,
    },
    SnapshotCreate(Snapshot),
    SnapshotDelete {
        name: String,
    },
    /// Replace the whole live tree with the tree of a snapshot.
    Restore {
        root: ChunkId,
        time: u64,
    },
}

impl Op {
    pub fn encode(&self) -> Vec<u8> {
        let mut e = Enc::new();
        match self {
            Op::Create {
                parent,
                name,
                ino,
                ftype,
                mode,
                uid,
                gid,
                time,
                target,
            } => {
                e.u8(1).u64(*parent).str(name).u64(*ino).u8(ftype.tag());
                e.u32(*mode).u32(*uid).u32(*gid).u64(*time).str(target);
            }
            Op::SetContent {
                ino,
                size,
                chunks,
                time,
            } => {
                e.u8(2)
                    .u64(*ino)
                    .u64(*size)
                    .u64(*time)
                    .u32(chunks.len() as u32);
                for c in chunks {
                    e.id(&c.id).u64(c.offset).u32(c.len);
                }
            }
            Op::SetAttr {
                ino,
                mode,
                uid,
                gid,
                atime,
                mtime,
                time,
            } => {
                e.u8(3).u64(*ino).opt_u32(*mode).opt_u32(*uid).opt_u32(*gid);
                e.opt_u64(*atime).opt_u64(*mtime).u64(*time);
            }
            Op::Remove { parent, name, time } => {
                e.u8(4).u64(*parent).str(name).u64(*time);
            }
            Op::Rename {
                parent,
                name,
                new_parent,
                new_name,
                time,
            } => {
                e.u8(5)
                    .u64(*parent)
                    .str(name)
                    .u64(*new_parent)
                    .str(new_name)
                    .u64(*time);
            }
            Op::SnapshotCreate(s) => {
                e.u8(6);
                s.encode(&mut e);
            }
            Op::SnapshotDelete { name } => {
                e.u8(7).str(name);
            }
            Op::Restore { root, time } => {
                e.u8(8).id(root).u64(*time);
            }
        }
        e.finish()
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        let mut d = Dec::new(b);
        let op = match d.u8()? {
            1 => Op::Create {
                parent: d.u64()?,
                name: d.str()?,
                ino: d.u64()?,
                ftype: FileType::from_tag(d.u8()?)?,
                mode: d.u32()?,
                uid: d.u32()?,
                gid: d.u32()?,
                time: d.u64()?,
                target: d.str()?,
            },
            2 => {
                let (ino, size, time) = (d.u64()?, d.u64()?, d.u64()?);
                let n = d.count(44)?;
                let mut chunks = Vec::with_capacity(n);
                for _ in 0..n {
                    chunks.push(ChunkRef {
                        id: d.id()?,
                        offset: d.u64()?,
                        len: d.u32()?,
                    });
                }
                Op::SetContent {
                    ino,
                    size,
                    chunks,
                    time,
                }
            }
            3 => Op::SetAttr {
                ino: d.u64()?,
                mode: d.opt_u32()?,
                uid: d.opt_u32()?,
                gid: d.opt_u32()?,
                atime: d.opt_u64()?,
                mtime: d.opt_u64()?,
                time: d.u64()?,
            },
            4 => Op::Remove {
                parent: d.u64()?,
                name: d.str()?,
                time: d.u64()?,
            },
            5 => Op::Rename {
                parent: d.u64()?,
                name: d.str()?,
                new_parent: d.u64()?,
                new_name: d.str()?,
                time: d.u64()?,
            },
            6 => Op::SnapshotCreate(Snapshot::decode(&mut d)?),
            7 => Op::SnapshotDelete { name: d.str()? },
            8 => Op::Restore {
                root: d.id()?,
                time: d.u64()?,
            },
            t => return Err(Error::corrupt(format!("unknown op tag {t}"))),
        };
        d.expect_end()?;
        Ok(op)
    }
}

pub fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(Error::InvalidArgument(format!(
            "invalid file name {name:?}"
        )));
    }
    if name.len() > MAX_NAME {
        return Err(Error::InvalidArgument(format!(
            "name longer than {MAX_NAME} bytes"
        )));
    }
    Ok(())
}

/// The complete metadata of a filesystem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetaState {
    /// Log sequence number of the last op applied.
    pub lsn: u64,
    pub next_ino: Ino,
    pub inodes: BTreeMap<Ino, Inode>,
    pub snapshots: BTreeMap<String, Snapshot>,
}

impl MetaState {
    pub fn new(time: u64, uid: u32, gid: u32) -> Self {
        let root = Inode {
            ino: ROOT,
            kind: Kind::Dir {
                parent: ROOT,
                entries: BTreeMap::new(),
            },
            mode: 0o755,
            uid,
            gid,
            atime: time,
            mtime: time,
            ctime: time,
        };
        let mut inodes = BTreeMap::new();
        inodes.insert(ROOT, root);
        Self {
            lsn: 0,
            next_ino: ROOT + 1,
            inodes,
            snapshots: BTreeMap::new(),
        }
    }

    pub fn get(&self, ino: Ino) -> Result<&Inode> {
        self.inodes
            .get(&ino)
            .ok_or_else(|| Error::NotFound(format!("inode {ino}")))
    }

    pub fn entries(&self, ino: Ino) -> Result<&BTreeMap<String, Ino>> {
        match &self.get(ino)?.kind {
            Kind::Dir { entries, .. } => Ok(entries),
            _ => Err(Error::NotADirectory(format!("inode {ino}"))),
        }
    }

    pub fn lookup(&self, parent: Ino, name: &str) -> Result<Ino> {
        self.entries(parent)?
            .get(name)
            .copied()
            .ok_or_else(|| Error::NotFound(name.to_string()))
    }

    pub fn parent_of(&self, dir: Ino) -> Result<Ino> {
        match &self.get(dir)?.kind {
            Kind::Dir { parent, .. } => Ok(*parent),
            _ => Err(Error::NotADirectory(format!("inode {dir}"))),
        }
    }

    /// Is `a` equal to `b` or one of `b`'s ancestors? (Used to stop
    /// `mv dir dir/sub`, which would detach a cycle from the tree.)
    pub fn is_ancestor_or_self(&self, a: Ino, b: Ino) -> Result<bool> {
        let mut cur = b;
        loop {
            if cur == a {
                return Ok(true);
            }
            if cur == ROOT {
                return Ok(false);
            }
            cur = self.parent_of(cur)?;
        }
    }

    pub fn count_subdirs(&self, ino: Ino) -> u32 {
        match self.entries(ino) {
            Ok(es) => es
                .values()
                .filter(|i| self.inodes.get(i).is_some_and(|n| n.is_dir()))
                .count() as u32,
            Err(_) => 0,
        }
    }

    /// Verify an op could be applied, without changing anything.
    pub fn check(&self, op: &Op) -> Result<()> {
        match op {
            Op::Create {
                parent,
                name,
                ino,
                ftype,
                target,
                ..
            } => {
                validate_name(name)?;
                if self.entries(*parent)?.contains_key(name) {
                    return Err(Error::AlreadyExists(name.clone()));
                }
                if self.inodes.contains_key(ino) || *ino < ROOT {
                    return Err(Error::corrupt(format!("inode {ino} already in use")));
                }
                if *ftype == FileType::Symlink && target.is_empty() {
                    return Err(Error::InvalidArgument("empty symlink target".into()));
                }
            }
            Op::SetContent {
                ino, size, chunks, ..
            } => {
                match self.get(*ino)?.kind {
                    Kind::File { .. } => {}
                    Kind::Dir { .. } => return Err(Error::IsADirectory(format!("inode {ino}"))),
                    Kind::Symlink { .. } => return Err(Error::InvalidArgument("symlink".into())),
                }
                let mut off = 0u64;
                for c in chunks {
                    if c.offset != off {
                        return Err(Error::corrupt("chunk offsets are not contiguous"));
                    }
                    off += c.len as u64;
                }
                if off != *size {
                    return Err(Error::corrupt("chunk lengths don't add up to file size"));
                }
            }
            Op::SetAttr { ino, .. } => {
                self.get(*ino)?;
            }
            Op::Remove { parent, name, .. } => {
                let ino = self.lookup(*parent, name)?;
                if let Kind::Dir { entries, .. } = &self.get(ino)?.kind {
                    if !entries.is_empty() {
                        return Err(Error::DirectoryNotEmpty(name.clone()));
                    }
                }
            }
            Op::Rename {
                parent,
                name,
                new_parent,
                new_name,
                ..
            } => {
                validate_name(new_name)?;
                let src = self.lookup(*parent, name)?;
                self.entries(*new_parent)?;
                let src_is_dir = self.get(src)?.is_dir();
                if src_is_dir && self.is_ancestor_or_self(src, *new_parent)? {
                    return Err(Error::InvalidArgument(
                        "cannot move a directory into itself".into(),
                    ));
                }
                if let Ok(dst) = self.lookup(*new_parent, new_name) {
                    if dst != src {
                        let dst_node = self.get(dst)?;
                        match (src_is_dir, &dst_node.kind) {
                            (true, Kind::Dir { entries, .. }) if !entries.is_empty() => {
                                return Err(Error::DirectoryNotEmpty(new_name.clone()))
                            }
                            (true, Kind::Dir { .. }) => {}
                            (true, _) => return Err(Error::NotADirectory(new_name.clone())),
                            (false, Kind::Dir { .. }) => {
                                return Err(Error::IsADirectory(new_name.clone()))
                            }
                            (false, _) => {}
                        }
                    }
                }
            }
            Op::SnapshotCreate(s) => {
                validate_name(&s.name)?;
                if self.snapshots.contains_key(&s.name) {
                    return Err(Error::AlreadyExists(format!("snapshot {}", s.name)));
                }
            }
            Op::SnapshotDelete { name } => {
                if !self.snapshots.contains_key(name) {
                    return Err(Error::NotFound(format!("snapshot {name}")));
                }
            }
            Op::Restore { .. } => {}
        }
        Ok(())
    }

    fn dir_mut(&mut self, ino: Ino) -> &mut BTreeMap<String, Ino> {
        match &mut self.inodes.get_mut(&ino).expect("checked").kind {
            Kind::Dir { entries, .. } => entries,
            _ => unreachable!("checked"),
        }
    }

    fn touch(&mut self, ino: Ino, time: u64) {
        if let Some(n) = self.inodes.get_mut(&ino) {
            n.mtime = time;
            n.ctime = time;
        }
    }

    /// Apply an op. `store` is only needed for `Restore`.
    pub fn apply(&mut self, op: &Op, store: &ChunkStore) -> Result<()> {
        self.check(op)?;
        match op {
            Op::Create {
                parent,
                name,
                ino,
                ftype,
                mode,
                uid,
                gid,
                time,
                target,
            } => {
                let kind = match ftype {
                    FileType::File => Kind::File {
                        size: 0,
                        chunks: vec![],
                    },
                    FileType::Dir => Kind::Dir {
                        parent: *parent,
                        entries: BTreeMap::new(),
                    },
                    FileType::Symlink => Kind::Symlink {
                        target: target.clone(),
                    },
                };
                let node = Inode {
                    ino: *ino,
                    kind,
                    mode: *mode & 0o7777,
                    uid: *uid,
                    gid: *gid,
                    atime: *time,
                    mtime: *time,
                    ctime: *time,
                };
                self.inodes.insert(*ino, node);
                self.dir_mut(*parent).insert(name.clone(), *ino);
                self.touch(*parent, *time);
                self.next_ino = self.next_ino.max(ino + 1);
            }
            Op::SetContent {
                ino,
                size,
                chunks,
                time,
            } => {
                let n = self.inodes.get_mut(ino).expect("checked");
                n.kind = Kind::File {
                    size: *size,
                    chunks: chunks.clone(),
                };
                n.mtime = *time;
                n.ctime = *time;
            }
            Op::SetAttr {
                ino,
                mode,
                uid,
                gid,
                atime,
                mtime,
                time,
            } => {
                let n = self.inodes.get_mut(ino).expect("checked");
                if let Some(m) = mode {
                    n.mode = m & 0o7777;
                }
                if let Some(u) = uid {
                    n.uid = *u;
                }
                if let Some(g) = gid {
                    n.gid = *g;
                }
                if let Some(a) = atime {
                    n.atime = *a;
                }
                if let Some(m) = mtime {
                    n.mtime = *m;
                }
                n.ctime = *time;
            }
            Op::Remove { parent, name, time } => {
                let ino = self.dir_mut(*parent).remove(name).expect("checked");
                self.inodes.remove(&ino);
                self.touch(*parent, *time);
            }
            Op::Rename {
                parent,
                name,
                new_parent,
                new_name,
                time,
            } => {
                let src = self.lookup(*parent, name)?;
                if *parent == *new_parent && name == new_name {
                    return Ok(());
                }
                if let Ok(dst) = self.lookup(*new_parent, new_name) {
                    if dst == src {
                        return Ok(());
                    }
                    self.inodes.remove(&dst);
                }
                self.dir_mut(*parent).remove(name);
                self.dir_mut(*new_parent).insert(new_name.clone(), src);
                if let Some(Inode {
                    kind: Kind::Dir { parent: p, .. },
                    ctime,
                    ..
                }) = self.inodes.get_mut(&src)
                {
                    *p = *new_parent;
                    *ctime = *time;
                }
                self.touch(*parent, *time);
                self.touch(*new_parent, *time);
            }
            Op::SnapshotCreate(s) => {
                self.snapshots.insert(s.name.clone(), s.clone());
            }
            Op::SnapshotDelete { name } => {
                self.snapshots.remove(name);
            }
            Op::Restore { root, .. } => {
                let (inodes, next_ino) = crate::merkle::restore_inodes(store, root)?;
                self.inodes = inodes;
                self.next_ino = next_ino;
            }
        }
        Ok(())
    }

    // ---- checkpoint encoding -------------------------------------------

    pub fn encode(&self) -> Vec<u8> {
        let mut e = Enc::new();
        e.u64(self.lsn)
            .u64(self.next_ino)
            .u32(self.inodes.len() as u32);
        for n in self.inodes.values() {
            n.encode(&mut e);
        }
        e.u32(self.snapshots.len() as u32);
        for s in self.snapshots.values() {
            s.encode(&mut e);
        }
        e.finish()
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        let mut d = Dec::new(b);
        let lsn = d.u64()?;
        let next_ino = d.u64()?;
        let n = d.count(45)?;
        let mut inodes = BTreeMap::new();
        for _ in 0..n {
            let node = Inode::decode(&mut d)?;
            inodes.insert(node.ino, node);
        }
        let n = d.count(60)?;
        let mut snapshots = BTreeMap::new();
        for _ in 0..n {
            let s = Snapshot::decode(&mut d)?;
            snapshots.insert(s.name.clone(), s);
        }
        d.expect_end()?;
        if !inodes.contains_key(&ROOT) {
            return Err(Error::corrupt("checkpoint has no root directory"));
        }
        Ok(Self {
            lsn,
            next_ino,
            inodes,
            snapshots,
        })
    }

    /// Structural consistency check (used by tests and `ohsnap fsck`):
    /// every directory entry points at a live inode, every inode except
    /// the root is reachable exactly once, and directory parent pointers
    /// agree with the tree.
    pub fn fsck(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let mut seen: BTreeMap<Ino, u32> = BTreeMap::new();
        for n in self.inodes.values() {
            if let Kind::Dir { entries, .. } = &n.kind {
                for (name, child) in entries {
                    *seen.entry(*child).or_default() += 1;
                    match self.inodes.get(child) {
                        None => problems.push(format!(
                            "dir {} entry {name:?} -> missing inode {child}",
                            n.ino
                        )),
                        Some(c) => {
                            if let Kind::Dir { parent, .. } = c.kind {
                                if parent != n.ino {
                                    problems.push(format!(
                                        "dir {child} has parent {parent}, but lives in {}",
                                        n.ino
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            if let Kind::File { size, chunks } = &n.kind {
                let total: u64 = chunks.iter().map(|c| c.len as u64).sum();
                if total != *size {
                    problems.push(format!(
                        "file {} size {size} != sum of chunks {total}",
                        n.ino
                    ));
                }
            }
            if n.ino >= self.next_ino {
                problems.push(format!("inode {} >= next_ino {}", n.ino, self.next_ino));
            }
        }
        for ino in self.inodes.keys() {
            let refs = seen.get(ino).copied().unwrap_or(0);
            if *ino != ROOT && refs != 1 {
                problems.push(format!("inode {ino} is referenced {refs} times"));
            }
        }
        problems
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, ChunkStore) {
        let d = tempfile::tempdir().unwrap();
        let s = ChunkStore::open(d.path(), crate::store::Layout::FanOut, 0, false).unwrap();
        (d, s)
    }

    fn create(parent: Ino, name: &str, ino: Ino, ftype: FileType) -> Op {
        Op::Create {
            parent,
            name: name.into(),
            ino,
            ftype,
            mode: 0o644,
            uid: 0,
            gid: 0,
            time: 1,
            target: String::new(),
        }
    }

    #[test]
    fn ops_roundtrip_through_bytes() {
        let ops = vec![
            create(1, "a", 2, FileType::File),
            Op::SetContent {
                ino: 2,
                size: 3,
                chunks: vec![ChunkRef {
                    id: ChunkId::of(b"abc"),
                    offset: 0,
                    len: 3,
                }],
                time: 5,
            },
            Op::SetAttr {
                ino: 2,
                mode: Some(0o600),
                uid: None,
                gid: Some(3),
                atime: None,
                mtime: Some(9),
                time: 9,
            },
            Op::Rename {
                parent: 1,
                name: "a".into(),
                new_parent: 1,
                new_name: "b".into(),
                time: 6,
            },
            Op::Remove {
                parent: 1,
                name: "b".into(),
                time: 7,
            },
            Op::SnapshotDelete { name: "x".into() },
            Op::Restore {
                root: ChunkId::of(b"r"),
                time: 8,
            },
        ];
        for op in ops {
            assert_eq!(Op::decode(&op.encode()).unwrap(), op);
        }
    }

    #[test]
    fn rename_into_own_subtree_is_rejected() {
        let (_d, s) = store();
        let mut m = MetaState::new(0, 0, 0);
        m.apply(&create(1, "a", 2, FileType::Dir), &s).unwrap();
        m.apply(&create(2, "b", 3, FileType::Dir), &s).unwrap();
        let bad = Op::Rename {
            parent: 1,
            name: "a".into(),
            new_parent: 3,
            new_name: "x".into(),
            time: 2,
        };
        assert!(m.check(&bad).is_err());
        assert!(m.fsck().is_empty());
    }

    #[test]
    fn rmdir_non_empty_fails_and_state_unchanged() {
        let (_d, s) = store();
        let mut m = MetaState::new(0, 0, 0);
        m.apply(&create(1, "a", 2, FileType::Dir), &s).unwrap();
        m.apply(&create(2, "f", 3, FileType::File), &s).unwrap();
        let before = m.clone();
        assert!(m
            .apply(
                &Op::Remove {
                    parent: 1,
                    name: "a".into(),
                    time: 3
                },
                &s
            )
            .is_err());
        assert_eq!(m, before);
    }

    #[test]
    fn checkpoint_roundtrip() {
        let (_d, s) = store();
        let mut m = MetaState::new(0, 0, 0);
        m.apply(&create(1, "a", 2, FileType::Dir), &s).unwrap();
        m.apply(&create(2, "f", 3, FileType::File), &s).unwrap();
        m.lsn = 42;
        assert_eq!(MetaState::decode(&m.encode()).unwrap(), m);
    }
}
