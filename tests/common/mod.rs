#![allow(dead_code)]
//! Helpers shared by the integration tests.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use ohsnap::engine::{Engine, Options};
use ohsnap::meta::FileType;

/// A fresh, initialised store in a temp dir.
pub fn fresh_store() -> (tempfile::TempDir, PathBuf) {
    fresh_store_v(ohsnap::format::CURRENT_VERSION)
}

pub fn fresh_store_v(version: u32) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    Engine::init(&root, version).unwrap();
    (dir, root)
}

/// Options for tests that don't care about real durability (much faster).
pub fn fast() -> Options {
    Options {
        fsync: false,
        cache_bytes: 8 << 20,
        checkpoint_every: 50,
        ..Options::default()
    }
}

pub fn open_fast(root: &std::path::Path) -> Engine {
    Engine::open(root, fast()).unwrap()
}

/// Walk the whole live tree: (dirs, files with contents).
pub fn snapshot_tree(e: &Engine) -> (BTreeSet<String>, BTreeMap<String, Vec<u8>>) {
    let mut dirs = BTreeSet::new();
    let mut files = BTreeMap::new();
    walk(e, "", &mut dirs, &mut files);
    (dirs, files)
}

fn walk(
    e: &Engine,
    path: &str,
    dirs: &mut BTreeSet<String>,
    files: &mut BTreeMap<String, Vec<u8>>,
) {
    dirs.insert(path.to_string());
    for (name, a) in e.list(if path.is_empty() { "/" } else { path }).unwrap() {
        let p = format!("{path}/{name}");
        match a.ftype {
            FileType::Dir => walk(e, &p, dirs, files),
            _ => {
                files.insert(p.clone(), e.read_file(&p).unwrap());
            }
        }
    }
}

pub fn rand_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}
