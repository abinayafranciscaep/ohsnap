//! Property-based tests (proptest). Each property is checked against
//! hundreds of randomly generated cases, and failures are shrunk to a
//! minimal example automatically.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::*;
use ohsnap::chunker::{chunks, ChunkerConfig};
use ohsnap::engine::Engine;
use proptest::prelude::*;

// ---------------------------------------------------------------------------
// 1. "Write then read always returns the same bytes"
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum DataOp {
    Write { offset: u32, len: u16, seed: u64 },
    Truncate { size: u32 },
    Flush,
    Reopen,
}

fn data_op() -> impl Strategy<Value = DataOp> {
    prop_oneof![
        6 => (0u32..200_000, 1u16..40_000, any::<u64>()).prop_map(|(offset, len, seed)| DataOp::Write { offset, len, seed }),
        1 => (0u32..250_000).prop_map(|size| DataOp::Truncate { size }),
        2 => Just(DataOp::Flush),
        1 => Just(DataOp::Reopen),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

    #[test]
    fn write_then_read_matches_model(ops in prop::collection::vec(data_op(), 1..25),
                                     probes in prop::collection::vec((0u32..260_000, 1u32..70_000), 3)) {
        let (_d, root) = fresh_store();
        let mut e = open_fast(&root);
        let ino = e.create(1, "f", 0o644, 0, 0).unwrap().ino;
        e.open_file(ino).unwrap();
        let mut model: Vec<u8> = Vec::new();
        for op in ops {
            match op {
                DataOp::Write { offset, len, seed } => {
                    let data = rand_bytes(seed, len as usize);
                    e.write(ino, offset as u64, &data).unwrap();
                    let end = offset as usize + data.len();
                    if model.len() < end { model.resize(end, 0); }
                    model[offset as usize..end].copy_from_slice(&data);
                }
                DataOp::Truncate { size } => {
                    e.setattr(ino, None, None, None, Some(size as u64), None, None).unwrap();
                    model.resize(size as usize, 0);
                }
                DataOp::Flush => e.flush(ino).unwrap(),
                DataOp::Reopen => {
                    e.release(ino).unwrap(); // close flushes
                    drop(e);
                    e = open_fast(&root);
                    e.open_file(ino).unwrap();
                }
            }
            prop_assert_eq!(e.getattr(ino).unwrap().size, model.len() as u64);
            for &(off, len) in &probes {
                let got = e.read(ino, off as u64, len).unwrap();
                let s = (off as usize).min(model.len());
                let t = (off as usize + len as usize).min(model.len());
                prop_assert_eq!(&got[..], &model[s..t]);
            }
        }
        e.release(ino).unwrap();
        drop(e);
        // After a clean reopen, reads come from chunks (not the write buffer).
        let e = open_fast(&root);
        prop_assert_eq!(e.read_file("/f").unwrap(), model);
        prop_assert!(e.scrub().unwrap().is_clean());
    }
}

// ---------------------------------------------------------------------------
// 2. Model-based test of the namespace, with crashes and snapshot restores
// ---------------------------------------------------------------------------

const DIRS: [&str; 4] = ["", "/a", "/b", "/a/c"];

fn file_path(i: u8) -> String {
    format!("{}/f{}", DIRS[(i / 4) as usize % 4], i % 4)
}

#[derive(Debug, Clone)]
enum NsOp {
    Write(u8, u64, u16),
    Remove(u8),
    Rename(u8, u8),
    Mkdir(u8),
    Rmdir(u8),
    Snapshot(u8),
    Restore(u8),
    Crash,
}

fn ns_op() -> impl Strategy<Value = NsOp> {
    prop_oneof![
        5 => (0u8..16, any::<u64>(), 0u16..30_000).prop_map(|(f, s, l)| NsOp::Write(f, s, l)),
        2 => (0u8..16).prop_map(NsOp::Remove),
        3 => (0u8..16, 0u8..16).prop_map(|(a, b)| NsOp::Rename(a, b)),
        1 => (1u8..4).prop_map(NsOp::Mkdir),
        1 => (1u8..4).prop_map(NsOp::Rmdir),
        1 => (0u8..3).prop_map(NsOp::Snapshot),
        1 => (0u8..3).prop_map(NsOp::Restore),
        1 => Just(NsOp::Crash),
    ]
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Model {
    dirs: BTreeSet<String>,
    files: BTreeMap<String, Vec<u8>>,
}

impl Model {
    fn add_dir_chain(&mut self, d: &str) {
        let mut cur = String::new();
        self.dirs.insert(String::new());
        for part in d.split('/').filter(|p| !p.is_empty()) {
            cur = format!("{cur}/{part}");
            self.dirs.insert(cur.clone());
        }
    }
    fn parent(p: &str) -> &str {
        p.rsplit_once('/').map(|(d, _)| d).unwrap_or("")
    }
    fn dir_empty(&self, d: &str) -> bool {
        let pre = format!("{d}/");
        !self.files.keys().any(|f| f.starts_with(&pre))
            && !self.dirs.iter().any(|x| x.starts_with(&pre))
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 40, ..ProptestConfig::default() })]

    #[test]
    fn namespace_matches_model(ops in prop::collection::vec(ns_op(), 1..40)) {
        let (_d, root) = fresh_store();
        let mut e = open_fast(&root);
        let mut m = Model::default();
        m.dirs.insert(String::new());
        let mut saved: BTreeMap<u8, (String, Model)> = BTreeMap::new();
        let mut snap_counter = 0;

        for op in ops {
            match op {
                NsOp::Write(f, seed, len) => {
                    let p = file_path(f);
                    let data = rand_bytes(seed, len as usize);
                    e.write_file(&p, &data).unwrap();
                    m.add_dir_chain(Model::parent(&p));
                    m.files.insert(p, data);
                }
                NsOp::Remove(f) => {
                    let p = file_path(f);
                    let r = e.remove_path(&p);
                    prop_assert_eq!(r.is_ok(), m.files.remove(&p).is_some());
                }
                NsOp::Rename(a, b) => {
                    let (pa, pb) = (file_path(a), file_path(b));
                    let r = e.rename_path(&pa, &pb);
                    let ok = m.files.contains_key(&pa) && m.dirs.contains(Model::parent(&pb));
                    prop_assert_eq!(r.is_ok(), ok, "rename {} -> {}: {:?}", pa, pb, r.err());
                    if ok && pa != pb {
                        let v = m.files.remove(&pa).unwrap();
                        m.files.insert(pb, v);
                    }
                }
                NsOp::Mkdir(d) => {
                    e.mkdir_p(DIRS[d as usize]).unwrap();
                    m.add_dir_chain(DIRS[d as usize]);
                }
                NsOp::Rmdir(d) => {
                    let p = DIRS[d as usize];
                    let r = e.remove_path(p);
                    let ok = m.dirs.contains(p) && m.dir_empty(p);
                    prop_assert_eq!(r.is_ok(), ok, "rmdir {}: {:?}", p, r.err());
                    if ok { m.dirs.remove(p); }
                }
                NsOp::Snapshot(slot) => {
                    snap_counter += 1;
                    let name = format!("s{snap_counter}");
                    e.snapshot_create(&name).unwrap();
                    saved.insert(slot, (name, m.clone()));
                }
                NsOp::Restore(slot) => {
                    if let Some((name, sm)) = saved.get(&slot) {
                        e.snapshot_restore(name).unwrap();
                        m = sm.clone();
                    }
                }
                NsOp::Crash => {
                    // Every op above was committed, so a crash loses nothing.
                    e.simulate_crash();
                    e = open_fast(&root);
                }
            }
            prop_assert!(e.fsck().is_empty(), "fsck: {:?}", e.fsck());
        }
        let (dirs, files) = snapshot_tree(&e);
        prop_assert_eq!(dirs, m.dirs);
        prop_assert_eq!(files, m.files);
        let scrub = e.scrub().unwrap();
        prop_assert!(scrub.is_clean(), "{:?}", scrub);
    }
}

// ---------------------------------------------------------------------------
// 3. Chunker properties
// ---------------------------------------------------------------------------

fn small_cfg() -> ChunkerConfig {
    ChunkerConfig::new(256, 1024, 4096)
}

proptest! {
    #[test]
    fn chunks_concatenate_to_input(data in prop::collection::vec(any::<u8>(), 0..50_000)) {
        let cfg = small_cfg();
        let joined: Vec<u8> = chunks(&data, &cfg).flatten().copied().collect();
        prop_assert_eq!(joined, data);
    }

    #[test]
    fn chunk_sizes_respect_bounds(seed: u64, len in 0usize..100_000) {
        let cfg = small_cfg();
        let data = rand_bytes(seed, len);
        let cs: Vec<_> = chunks(&data, &cfg).collect();
        for (i, c) in cs.iter().enumerate() {
            prop_assert!(c.len() <= cfg.max);
            if i + 1 < cs.len() { prop_assert!(c.len() >= cfg.min); }
        }
    }

    #[test]
    fn chunking_is_deterministic(seed: u64, len in 0usize..30_000) {
        let data = rand_bytes(seed, len);
        let a: Vec<_> = chunks(&data, &small_cfg()).collect();
        let b: Vec<_> = chunks(&data, &small_cfg()).collect();
        prop_assert_eq!(a, b);
    }

    /// The point of CDC: a small edit anywhere only changes the chunks near it.
    #[test]
    fn small_edit_changes_few_chunks(seed: u64, pos_frac in 0.0f64..1.0, insert in prop::collection::vec(any::<u8>(), 1..20)) {
        let cfg = small_cfg();
        let data = rand_bytes(seed, 200_000);
        let pos = (pos_frac * data.len() as f64) as usize;
        let mut edited = data.clone();
        edited.splice(pos..pos, insert);
        let before: std::collections::HashSet<&[u8]> = chunks(&data, &cfg).collect();
        let after: Vec<&[u8]> = chunks(&edited, &cfg).collect();
        let changed = after.iter().filter(|c| !before.contains(*c)).count();
        // The chunk containing the edit always changes. Because cut search
        // skips the first `min` bytes of each chunk, the new boundary can take
        // a few chunks to fall back in step with the old ones. What matters is
        // that the damage is bounded and local, not proportional to file size.
        // Measured (examples/cdc_resync.rs): mean ~1.05 changed chunks, rare
        // tail up to ~9. The per-case bound is loose; the average is checked
        // strictly in `average_edit_damage_is_about_one_chunk` below.
        prop_assert!(changed <= 16, "{} of {} chunks changed", changed, after.len());
    }
}

#[test]
fn average_edit_damage_is_about_one_chunk() {
    let cfg = small_cfg();
    let trials = 60;
    let mut total = 0;
    for t in 0..trials {
        let data = rand_bytes(t + 1, 300_000);
        let pos = (t as usize * 7919 * 13) % data.len();
        let mut ed = data.clone();
        ed.insert(pos, 0xAB);
        let before: std::collections::HashSet<&[u8]> = chunks(&data, &cfg).collect();
        total += chunks(&ed, &cfg).filter(|c| !before.contains(*c)).count();
    }
    let mean = total as f64 / trials as f64;
    assert!(mean < 1.6, "mean changed chunks per 1-byte insert = {mean}");
}

// ---------------------------------------------------------------------------
// 4. Decoders never panic, the WAL recovers any prefix
// ---------------------------------------------------------------------------

proptest! {
    #[test]
    fn decoders_never_panic(bytes in prop::collection::vec(any::<u8>(), 0..2000)) {
        let _ = ohsnap::meta::Op::decode(&bytes);
        let _ = ohsnap::meta::MetaState::decode(&bytes);
        let _ = ohsnap::merkle::TreeNode::decode(&bytes);
        let _ = ohsnap::engine::decode_checkpoint(&bytes);
        let _ = ohsnap::format::Header::decode(&bytes);
        let _ = ohsnap::wal::scan(&bytes);
    }

    #[test]
    fn wal_truncated_anywhere_recovers_a_prefix(names in prop::collection::vec("[a-z]{1,12}", 1..20), cut_frac in 0.0f64..1.0) {
        let ops: Vec<_> = names.iter().map(|n| ohsnap::meta::Op::SnapshotDelete { name: n.clone() }).collect();
        let mut log = Vec::new();
        for (i, op) in ops.iter().enumerate() {
            log.extend(ohsnap::wal::frame(i as u64 + 1, &op.encode()));
        }
        let cut = (cut_frac * log.len() as f64) as usize;
        let (got, good) = ohsnap::wal::scan(&log[..cut]);
        prop_assert!(good <= cut);
        prop_assert!(got.len() <= ops.len());
        for (i, (lsn, op)) in got.iter().enumerate() {
            prop_assert_eq!(*lsn, i as u64 + 1);
            prop_assert_eq!(op, &ops[i]);
        }
    }

    #[test]
    fn wal_bit_flip_never_yields_wrong_record(names in prop::collection::vec("[a-z]{1,12}", 2..10), flip in any::<prop::sample::Index>(), bit in 0u8..8) {
        let ops: Vec<_> = names.iter().map(|n| ohsnap::meta::Op::SnapshotDelete { name: n.clone() }).collect();
        let mut log = Vec::new();
        for (i, op) in ops.iter().enumerate() {
            log.extend(ohsnap::wal::frame(i as u64 + 1, &op.encode()));
        }
        let at = flip.index(log.len());
        log[at] ^= 1 << bit;
        let (got, _) = ohsnap::wal::scan(&log);
        // Every record we get back must be one that was really written.
        for (i, (_, op)) in got.iter().enumerate() {
            prop_assert_eq!(op, &ops[i]);
        }
        prop_assert!(got.len() < ops.len(), "a corrupted record was accepted");
    }
}

#[test]
fn engine_init_refuses_existing_store() {
    let (_d, root) = fresh_store();
    assert!(Engine::init(&root, 2).is_err());
}
