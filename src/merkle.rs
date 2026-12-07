//! Merkle-tree snapshots.
//!
//! A snapshot turns the live directory tree into immutable *tree nodes*
//! stored in the same content-addressed store as file chunks:
//!
//! ```text
//!            root (Dir)  id = H(entries: "docs"->A, "a.txt"->B)
//!           /          \
//!   A = Dir(...)    B = File(chunks: c1, c2)
//! ```
//!
//! Each node's id is the hash of its encoding, and a directory's encoding
//! contains its children's ids. So:
//!
//! * **Cheap snapshots.** If a subtree didn't change since the last snapshot,
//!   it encodes to the same bytes, gets the same id, and the store already
//!   has it. A snapshot costs O(changed metadata), never O(data).
//! * **Fast diff.** If two subtrees have the same id they are identical, so
//!   `diff` skips them without looking inside.
//! * **Verifiable.** Re-hashing from the root down proves every file in the
//!   snapshot is exactly what was saved (one 32-byte root to trust).

use std::collections::{BTreeMap, HashSet};

use crate::codec::{Dec, Enc};
use crate::error::{Error, Result};
use crate::hash::ChunkId;
use crate::meta::{ChunkRef, Ino, Inode, Kind, MetaState, ROOT};
use crate::store::ChunkStore;

const NODE_VERSION: u8 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attrs {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeNode {
    File {
        attrs: Attrs,
        size: u64,
        chunks: Vec<(ChunkId, u32)>,
    },
    Dir {
        attrs: Attrs,
        entries: Vec<(String, ChunkId)>,
    },
    Symlink {
        attrs: Attrs,
        target: String,
    },
}

impl TreeNode {
    pub fn encode(&self) -> Vec<u8> {
        let mut e = Enc::new();
        e.u8(NODE_VERSION);
        let a = |e: &mut Enc, a: &Attrs| {
            e.u32(a.mode).u32(a.uid).u32(a.gid).u64(a.mtime);
        };
        match self {
            TreeNode::File {
                attrs,
                size,
                chunks,
            } => {
                e.u8(b'F');
                a(&mut e, attrs);
                e.u64(*size).u32(chunks.len() as u32);
                for (id, len) in chunks {
                    e.id(id).u32(*len);
                }
            }
            TreeNode::Dir { attrs, entries } => {
                e.u8(b'D');
                a(&mut e, attrs);
                e.u32(entries.len() as u32);
                for (name, id) in entries {
                    e.str(name).id(id);
                }
            }
            TreeNode::Symlink { attrs, target } => {
                e.u8(b'L');
                a(&mut e, attrs);
                e.str(target);
            }
        }
        e.finish()
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        let mut d = Dec::new(b);
        let v = d.u8()?;
        if v != NODE_VERSION {
            return Err(Error::corrupt(format!("unknown tree node version {v}")));
        }
        let tag = d.u8()?;
        let attrs = Attrs {
            mode: d.u32()?,
            uid: d.u32()?,
            gid: d.u32()?,
            mtime: d.u64()?,
        };
        let node = match tag {
            b'F' => {
                let size = d.u64()?;
                let n = d.count(36)?;
                let mut chunks = Vec::with_capacity(n);
                for _ in 0..n {
                    chunks.push((d.id()?, d.u32()?));
                }
                TreeNode::File {
                    attrs,
                    size,
                    chunks,
                }
            }
            b'D' => {
                let n = d.count(36)?;
                let mut entries = Vec::with_capacity(n);
                for _ in 0..n {
                    entries.push((d.str()?, d.id()?));
                }
                TreeNode::Dir { attrs, entries }
            }
            b'L' => TreeNode::Symlink {
                attrs,
                target: d.str()?,
            },
            t => return Err(Error::corrupt(format!("unknown tree node tag {t}"))),
        };
        d.expect_end()?;
        Ok(node)
    }

    pub fn attrs(&self) -> &Attrs {
        match self {
            TreeNode::File { attrs, .. }
            | TreeNode::Dir { attrs, .. }
            | TreeNode::Symlink { attrs, .. } => attrs,
        }
    }
}

pub fn load(store: &ChunkStore, id: &ChunkId) -> Result<TreeNode> {
    TreeNode::decode(&store.get(id)?)
}

/// Summary of a built tree.
#[derive(Debug, Default, Clone, Copy)]
pub struct BuildStats {
    pub files: u64,
    pub logical_bytes: u64,
    pub nodes_new: u64,
    pub nodes_reused: u64,
}

/// Write the tree for the current state into the store and return its root id.
pub fn build(state: &MetaState, store: &ChunkStore) -> Result<(ChunkId, BuildStats)> {
    let mut stats = BuildStats::default();
    let id = build_node(state, store, ROOT, &mut stats)?;
    Ok((id, stats))
}

fn build_node(
    state: &MetaState,
    store: &ChunkStore,
    ino: Ino,
    st: &mut BuildStats,
) -> Result<ChunkId> {
    let n = state.get(ino)?;
    let attrs = Attrs {
        mode: n.mode,
        uid: n.uid,
        gid: n.gid,
        mtime: n.mtime,
    };
    let node = match &n.kind {
        Kind::File { size, chunks } => {
            st.files += 1;
            st.logical_bytes += size;
            TreeNode::File {
                attrs,
                size: *size,
                chunks: chunks.iter().map(|c| (c.id, c.len)).collect(),
            }
        }
        Kind::Dir { entries, .. } => {
            let mut out = Vec::with_capacity(entries.len());
            for (name, child) in entries {
                out.push((name.clone(), build_node(state, store, *child, st)?));
            }
            TreeNode::Dir {
                attrs,
                entries: out,
            }
        }
        Kind::Symlink { target } => TreeNode::Symlink {
            attrs,
            target: target.clone(),
        },
    };
    let (id, new) = store.put(&node.encode())?;
    if new {
        st.nodes_new += 1;
    } else {
        st.nodes_reused += 1;
    }
    Ok(id)
}

/// Rebuild an inode table from a snapshot tree. Inode numbers are assigned
/// fresh in depth-first order, so the result is deterministic.
pub fn restore_inodes(store: &ChunkStore, root: &ChunkId) -> Result<(BTreeMap<Ino, Inode>, Ino)> {
    let mut inodes = BTreeMap::new();
    let mut next = ROOT;
    restore_node(store, root, ROOT, &mut next, &mut inodes)?;
    Ok((inodes, next))
}

fn restore_node(
    store: &ChunkStore,
    id: &ChunkId,
    parent: Ino,
    next: &mut Ino,
    out: &mut BTreeMap<Ino, Inode>,
) -> Result<Ino> {
    let ino = *next;
    *next += 1;
    let node = load(store, id)?;
    let a = node.attrs().clone();
    let kind = match node {
        TreeNode::File { size, chunks, .. } => {
            let mut off = 0;
            let chunks = chunks
                .into_iter()
                .map(|(id, len)| {
                    let c = ChunkRef {
                        id,
                        offset: off,
                        len,
                    };
                    off += len as u64;
                    c
                })
                .collect();
            Kind::File { size, chunks }
        }
        TreeNode::Dir { entries, .. } => {
            let mut map = BTreeMap::new();
            for (name, child) in entries {
                let cino = restore_node(store, &child, ino, next, out)?;
                map.insert(name, cino);
            }
            Kind::Dir {
                parent,
                entries: map,
            }
        }
        TreeNode::Symlink { target, .. } => Kind::Symlink { target },
    };
    out.insert(
        ino,
        Inode {
            ino,
            kind,
            mode: a.mode,
            uid: a.uid,
            gid: a.gid,
            atime: a.mtime,
            mtime: a.mtime,
            ctime: a.mtime,
        },
    );
    Ok(ino)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChangeKind {
    Added,
    Removed,
    Modified,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Change {
    pub path: String,
    pub kind: ChangeKind,
}

/// Compare two trees. Identical subtrees (same id) are skipped instantly.
pub fn diff(store: &ChunkStore, a: &ChunkId, b: &ChunkId) -> Result<Vec<Change>> {
    let mut out = Vec::new();
    diff_node(store, "", a, b, &mut out)?;
    Ok(out)
}

fn diff_node(
    store: &ChunkStore,
    path: &str,
    a: &ChunkId,
    b: &ChunkId,
    out: &mut Vec<Change>,
) -> Result<()> {
    if a == b {
        return Ok(());
    }
    let (na, nb) = (load(store, a)?, load(store, b)?);
    match (&na, &nb) {
        (TreeNode::Dir { entries: ea, .. }, TreeNode::Dir { entries: eb, .. }) => {
            let ma: BTreeMap<_, _> = ea.iter().cloned().collect();
            let mb: BTreeMap<_, _> = eb.iter().cloned().collect();
            for (name, ida) in &ma {
                let p = format!("{path}/{name}");
                match mb.get(name) {
                    None => out.push(Change {
                        path: p,
                        kind: ChangeKind::Removed,
                    }),
                    Some(idb) => diff_node(store, &p, ida, idb, out)?,
                }
            }
            for name in mb.keys() {
                if !ma.contains_key(name) {
                    out.push(Change {
                        path: format!("{path}/{name}"),
                        kind: ChangeKind::Added,
                    });
                }
            }
            if ea.len() == eb.len()
                && ma.keys().eq(mb.keys())
                && na.attrs() != nb.attrs()
                && out.is_empty()
            {
                // Only the directory's own attributes changed.
                out.push(Change {
                    path: if path.is_empty() {
                        "/".into()
                    } else {
                        path.into()
                    },
                    kind: ChangeKind::Modified,
                });
            }
        }
        _ => out.push(Change {
            path: if path.is_empty() {
                "/".into()
            } else {
                path.into()
            },
            kind: ChangeKind::Modified,
        }),
    }
    Ok(())
}

/// Look up a path inside a snapshot tree.
pub fn resolve(store: &ChunkStore, root: &ChunkId, path: &str) -> Result<TreeNode> {
    let mut node = load(store, root)?;
    for part in path.split('/').filter(|p| !p.is_empty()) {
        let next = match &node {
            TreeNode::Dir { entries, .. } => entries
                .iter()
                .find(|(n, _)| n == part)
                .map(|(_, id)| *id)
                .ok_or_else(|| Error::NotFound(path.to_string()))?,
            _ => return Err(Error::NotADirectory(path.to_string())),
        };
        node = load(store, &next)?;
    }
    Ok(node)
}

/// Read a whole file out of a snapshot.
pub fn read_file(store: &ChunkStore, root: &ChunkId, path: &str) -> Result<Vec<u8>> {
    match resolve(store, root, path)? {
        TreeNode::File { chunks, size, .. } => {
            let mut out = Vec::with_capacity(size as usize);
            for (id, _) in chunks {
                out.extend_from_slice(&store.get(&id)?);
            }
            Ok(out)
        }
        TreeNode::Dir { .. } => Err(Error::IsADirectory(path.to_string())),
        TreeNode::Symlink { target, .. } => Ok(target.into_bytes()),
    }
}

/// Add every object id reachable from `root` (tree nodes *and* data chunks)
/// to `set`. Subtrees already in the set are skipped, so marking N similar
/// snapshots costs about one tree plus the differences.
pub fn mark_reachable(
    store: &ChunkStore,
    root: &ChunkId,
    set: &mut HashSet<ChunkId>,
) -> Result<()> {
    if !set.insert(*root) {
        return Ok(());
    }
    match load(store, root)? {
        TreeNode::File { chunks, .. } => {
            for (id, _) in chunks {
                set.insert(id);
            }
        }
        TreeNode::Dir { entries, .. } => {
            for (_, id) in entries {
                mark_reachable(store, &id, set)?;
            }
        }
        TreeNode::Symlink { .. } => {}
    }
    Ok(())
}

#[derive(Debug, Default, Clone)]
pub struct VerifyReport {
    pub nodes: u64,
    pub chunks: u64,
    pub bytes: u64,
    pub errors: Vec<String>,
}

/// Re-hash every node and chunk under `root`, straight from disk.
pub fn verify(store: &ChunkStore, root: &ChunkId) -> VerifyReport {
    let mut r = VerifyReport::default();
    let mut seen = HashSet::new();
    verify_node(store, "", root, &mut seen, &mut r);
    r
}

fn verify_node(
    store: &ChunkStore,
    path: &str,
    id: &ChunkId,
    seen: &mut HashSet<ChunkId>,
    r: &mut VerifyReport,
) {
    if !seen.insert(*id) {
        return;
    }
    let bytes = match store.read_verified(id) {
        Ok(b) => b,
        Err(e) => {
            r.errors
                .push(format!("{}: tree node {}: {e}", display(path), id.short()));
            return;
        }
    };
    r.nodes += 1;
    let node = match TreeNode::decode(&bytes) {
        Ok(n) => n,
        Err(e) => {
            r.errors.push(format!("{}: {e}", display(path)));
            return;
        }
    };
    match node {
        TreeNode::File { chunks, .. } => {
            for (cid, len) in chunks {
                if !seen.insert(cid) {
                    continue;
                }
                match store.read_verified(&cid) {
                    Ok(b) if b.len() == len as usize => {
                        r.chunks += 1;
                        r.bytes += len as u64;
                    }
                    Ok(b) => r.errors.push(format!(
                        "{}: chunk {} has length {} not {len}",
                        display(path),
                        cid.short(),
                        b.len()
                    )),
                    Err(e) => r.errors.push(format!("{}: {e}", display(path))),
                }
            }
        }
        TreeNode::Dir { entries, .. } => {
            for (name, cid) in entries {
                verify_node(store, &format!("{path}/{name}"), &cid, seen, r);
            }
        }
        TreeNode::Symlink { .. } => {}
    }
}

fn display(p: &str) -> &str {
    if p.is_empty() {
        "/"
    } else {
        p
    }
}
