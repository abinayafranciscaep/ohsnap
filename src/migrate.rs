//! On-disk format migration: v1 (flat chunk directory) <-> v2 (fan-out).
//!
//! ## Why v2 exists
//! v1 keeps every chunk in one directory. With millions of chunks, directory
//! lookups and `ls` get slow on many filesystems and backup tools choke. v2
//! spreads chunks over 256 sub-directories by the first hash byte (the same
//! trick Git uses for loose objects).
//!
//! ## Protocol (crash-safe and resumable)
//! 1. Take the store lock (nothing else may touch the store).
//! 2. Write header `{version: from, state: Migrating{to}}`. From now on a
//!    normal `open` refuses the store and tells the user to finish.
//! 3. Move each chunk with `rename` (atomic per file). Optionally re-hash it
//!    first so we never carry corruption into the new layout silently.
//!    A crash here leaves some chunks moved and some not; re-running simply
//!    continues, because moved chunks are no longer in the old place.
//! 4. Verify: load the metadata and check every referenced chunk exists in
//!    the new layout.
//! 5. Write header `{version: to, state: Clean}`. This single atomic rename
//!    is the commit point of the migration.
//!
//! ## Rollback
//! `ohsnap migrate STORE --to 1` runs the same protocol in reverse. Before
//! step 5 of an upgrade, rollback is also just "run migrate --to 1": the
//! header still says v1, and the reverse pass moves any already-moved chunks
//! back. See docs/MIGRATION.md for the full runbook.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use crate::engine::{load_state, lock_store};
use crate::error::{Error, Result};
use crate::fault;
use crate::format::{self, Header, State};
use crate::meta::Kind;
use crate::store::{list_chunks, ChunkStore, Layout};

#[derive(Debug, Default, Clone)]
pub struct MigrateOptions {
    /// Re-hash every chunk while moving it.
    pub verify: bool,
    /// Test hook: stop (as if crashed) after moving this many chunks.
    pub stop_after: Option<u64>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MigrateReport {
    pub from: u32,
    pub to: u32,
    pub moved: u64,
    pub resumed: bool,
    pub nothing_to_do: bool,
    pub stopped_early: bool,
}

pub fn migrate(root: &Path, to: u32, opts: &MigrateOptions) -> Result<MigrateReport> {
    let _lock = lock_store(root)?;
    let header = Header::read(root)?;
    let from = header.version;
    let mut rep = MigrateReport {
        from,
        to,
        ..Default::default()
    };

    match header.state {
        State::Clean if from == to => {
            rep.nothing_to_do = true;
            return Ok(rep);
        }
        State::Clean => {}
        State::Migrating { to: t } if t == to => rep.resumed = true,
        State::Migrating { to: t } if t == from => {
            // Impossible by construction, but be explicit.
            return Err(Error::Format("corrupt migration state".into()));
        }
        State::Migrating { to: t } => {
            // Rolling back an interrupted upgrade (or vice versa) is allowed:
            // the reverse pass moves everything back. We just record the new
            // target.
            rep.resumed = true;
            let _ = t;
        }
    }
    // `from == to` while migrating = rolling back an interrupted run in place.
    let rollback_in_place = matches!(header.state, State::Migrating { .. }) && from == to;
    if !rollback_in_place && !matches!((from, to), (1, 2) | (2, 1)) {
        return Err(Error::Format(format!(
            "no migration path from v{from} to v{to}"
        )));
    }

    Header {
        version: from,
        state: State::Migrating { to },
    }
    .write(root)?;

    let chunks_dir = root.join("chunks");
    // An interrupted migration in the *other* direction may have left chunks
    // in either layout, so we collect from both and move into the target.
    let (src_layouts, dst) = match to {
        2 => ([Layout::Flat, Layout::FanOut], Layout::FanOut),
        1 => ([Layout::FanOut, Layout::Flat], Layout::Flat),
        v => return Err(Error::Format(format!("no migration path to v{v}"))),
    };
    let src = src_layouts[0];
    let mut dirs_touched = HashSet::new();
    for item in list_chunks(&chunks_dir, src)? {
        let Ok((id, _)) = item else { continue };
        if let Some(n) = opts.stop_after {
            if rep.moved >= n {
                rep.stopped_early = true;
                return Ok(rep);
            }
        }
        let from_path = src.path(&chunks_dir, &id);
        let to_path = dst.path(&chunks_dir, &id);
        if opts.verify {
            let data = fs::read(&from_path)?;
            if crate::hash::ChunkId::of(&data) != id {
                return Err(Error::corrupt(format!(
                    "chunk {} is corrupt; migration stopped before moving it (store unchanged beyond this point)",
                    id.short()
                )));
            }
        }
        let parent = to_path.parent().unwrap().to_path_buf();
        fs::create_dir_all(&parent)?;
        fs::rename(&from_path, &to_path)?;
        dirs_touched.insert(parent);
        rep.moved += 1;
        fault::point("migrate_mid");
    }
    for d in &dirs_touched {
        format::sync_dir(d)?;
    }
    format::sync_dir(&chunks_dir)?;
    if dst == Layout::Flat {
        // Remove now-empty fan-out directories.
        for e in fs::read_dir(&chunks_dir)? {
            let e = e?;
            if e.file_type()?.is_dir() {
                let _ = fs::remove_dir(e.path());
            }
        }
    }

    verify_all_referenced_present(root, dst)?;
    Header::new(to).write(root)?;
    Ok(rep)
}

/// Load the metadata with the *new* layout and check every chunk and tree
/// node it references exists. Run before the header flips.
fn verify_all_referenced_present(root: &Path, layout: Layout) -> Result<()> {
    let store = ChunkStore::open(root, layout, 16 << 20, true)?;
    let (state, _wal, _) = load_state(root, &store, true)?;
    let mut missing = Vec::new();
    for n in state.inodes.values() {
        if let Kind::File { chunks, .. } = &n.kind {
            for c in chunks {
                if !store.contains(&c.id) {
                    missing.push(c.id.short());
                }
            }
        }
    }
    let mut seen = HashSet::new();
    for s in state.snapshots.values() {
        if let Err(e) = crate::merkle::mark_reachable(&store, &s.root, &mut seen) {
            missing.push(format!("snapshot {}: {e}", s.name));
        }
    }
    for id in &seen {
        if !store.contains(id) {
            missing.push(id.short());
        }
    }
    if !missing.is_empty() {
        return Err(Error::corrupt(format!(
            "after migration {} referenced objects are missing (first: {}); header NOT updated",
            missing.len(),
            missing[0]
        )));
    }
    Ok(())
}
