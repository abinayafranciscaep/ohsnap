//! Snapshots, dedup, tamper detection, scrub and gc.

mod common;

use common::*;
use ohsnap::error::Error;
use ohsnap::merkle::{Change, ChangeKind};
use std::sync::atomic::Ordering;

#[test]
fn snapshot_diff_restore_roundtrip() {
    let (_d, root) = fresh_store();
    let e = open_fast(&root);
    e.write_file("/docs/a.txt", b"version 1").unwrap();
    e.write_file("/docs/b.txt", b"bbb").unwrap();
    e.snapshot_create("v1").unwrap();

    e.write_file("/docs/a.txt", b"version 2").unwrap();
    e.remove_path("/docs/b.txt").unwrap();
    e.write_file("/new/c.txt", b"ccc").unwrap();

    let mut d = e.snapshot_diff("v1", "HEAD").unwrap();
    d.sort();
    assert_eq!(
        d,
        vec![
            Change {
                path: "/docs/a.txt".into(),
                kind: ChangeKind::Modified
            },
            Change {
                path: "/docs/b.txt".into(),
                kind: ChangeKind::Removed
            },
            Change {
                path: "/new".into(),
                kind: ChangeKind::Added
            },
        ]
    );
    assert_eq!(e.snapshot_read("v1", "/docs/a.txt").unwrap(), b"version 1");

    e.snapshot_restore("v1").unwrap();
    assert_eq!(e.read_file("/docs/a.txt").unwrap(), b"version 1");
    assert_eq!(e.read_file("/docs/b.txt").unwrap(), b"bbb");
    assert!(matches!(e.read_file("/new/c.txt"), Err(Error::NotFound(_))));
    assert!(e.fsck().is_empty());

    // Restore is logged: it survives a crash right after.
    e.simulate_crash();
    let e = open_fast(&root);
    assert_eq!(e.read_file("/docs/a.txt").unwrap(), b"version 1");
    // And the filesystem is fully usable after a restore (inode numbering).
    e.write_file("/docs/z.txt", b"after restore").unwrap();
    assert!(e.fsck().is_empty());
}

#[test]
fn snapshots_are_cheap_and_share_everything_unchanged() {
    let (_d, root) = fresh_store();
    let e = open_fast(&root);
    for i in 0..50 {
        e.write_file(&format!("/dir{}/f{i}", i % 5), &rand_bytes(i, 50_000))
            .unwrap();
    }
    e.snapshot_create("a").unwrap();
    let before = e.store().stats.new_chunks.load(Ordering::Relaxed);
    e.snapshot_create("b").unwrap(); // nothing changed
    let after = e.store().stats.new_chunks.load(Ordering::Relaxed);
    assert_eq!(
        before, after,
        "an unchanged snapshot must not store anything new"
    );

    e.write_file("/dir3/f3", b"changed").unwrap();
    e.snapshot_create("c").unwrap();
    let new_objects = e.store().stats.new_chunks.load(Ordering::Relaxed) - after;
    // new data chunk + new file node + new dir3 node + new root node
    assert!(
        new_objects <= 4,
        "changing one file stored {new_objects} new objects"
    );
    assert_eq!(e.snapshot_diff("b", "c").unwrap().len(), 1);
}

#[test]
fn dedup_identical_and_similar_files() {
    let (_d, root) = fresh_store();
    let e = open_fast(&root);
    let big = rand_bytes(7, 2 << 20);
    e.write_file("/a", &big).unwrap();
    e.write_file("/b", &big).unwrap();
    let mut edited = big.clone();
    edited.splice(1_000_000..1_000_000, b"a small insertion".iter().copied());
    e.write_file("/c", &edited).unwrap();
    let s = e.stats().unwrap();
    assert!(s.dedup_ratio > 2.8, "dedup ratio {}", s.dedup_ratio);
}

#[test]
fn tampering_is_detected_on_read_scrub_and_verify() {
    let (_d, root) = fresh_store();
    let e = open_fast(&root);
    e.write_file("/victim", &rand_bytes(3, 100_000)).unwrap();
    e.write_file("/bystander", &rand_bytes(4, 100_000)).unwrap();
    e.snapshot_create("s").unwrap();
    drop(e);

    // Flip one byte of one chunk file belonging to /victim.
    let e = open_fast(&root);
    let ino = e.resolve("/victim").unwrap();
    let _ = e.read(ino, 0, 10).unwrap();
    let victim_chunk = {
        let r = e.snapshot_verify("s").unwrap();
        assert!(r.errors.is_empty());
        // find a chunk of /victim via its tree node
        let root_id = e.tree_root("s").unwrap();
        match ohsnap::merkle::resolve(e.store(), &root_id, "/victim").unwrap() {
            ohsnap::merkle::TreeNode::File { chunks, .. } => chunks[0].0,
            _ => unreachable!(),
        }
    };
    drop(e);
    let e = open_fast(&root);
    let path = e.store().path_of(&victim_chunk);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[10] ^= 0x40;
    std::fs::write(&path, bytes).unwrap();

    assert!(
        matches!(e.read_file("/victim"), Err(Error::Corrupt(_))),
        "corrupt read must fail, not return bad data"
    );
    assert!(e.read_file("/bystander").is_ok(), "other files unaffected");
    let scrub = e.scrub().unwrap();
    assert!(!scrub.is_clean());
    assert_eq!(scrub.corrupt.len(), 1);
    assert!(!e.snapshot_verify("s").unwrap().errors.is_empty());
    assert!(
        e.snapshot_restore("s").is_err(),
        "restoring a damaged snapshot must be refused"
    );
}

#[test]
fn gc_frees_garbage_but_keeps_snapshot_data() {
    let (_d, root) = fresh_store();
    let e = open_fast(&root);
    let keep = rand_bytes(1, 300_000);
    e.write_file("/keep", &keep).unwrap();
    e.write_file("/tmp", &rand_bytes(2, 300_000)).unwrap();
    e.snapshot_create("s").unwrap();
    e.remove_path("/keep").unwrap(); // only the snapshot references it now
    e.write_file("/garbage", &rand_bytes(3, 300_000)).unwrap();
    e.remove_path("/garbage").unwrap(); // referenced by nothing

    let r = e.gc().unwrap();
    assert!(r.chunks_removed > 0 && r.bytes_freed >= 250_000, "{r:?}");
    assert_eq!(e.snapshot_read("s", "/keep").unwrap(), keep);
    assert!(e.scrub().unwrap().is_clean());

    e.snapshot_delete("s").unwrap();
    let r2 = e.gc().unwrap();
    assert!(
        r2.bytes_freed >= 250_000,
        "deleting the snapshot should free /keep's data: {r2:?}"
    );
    assert!(e.scrub().unwrap().is_clean());
}

#[test]
fn posix_edge_cases() {
    let (_d, root) = fresh_store();
    let e = open_fast(&root);
    e.mkdir_p("/a/b").unwrap();
    e.write_file("/a/b/f", b"x").unwrap();
    assert!(matches!(
        e.remove_path("/a"),
        Err(Error::DirectoryNotEmpty(_))
    ));
    assert!(matches!(
        e.rename_path("/a", "/a/b/inside"),
        Err(Error::InvalidArgument(_))
    ));
    e.mkdir_p("/d").unwrap();
    assert!(matches!(
        e.rename_path("/a/b/f", "/d"),
        Err(Error::IsADirectory(_))
    ));
    e.write_file("/g", b"g").unwrap();
    assert!(matches!(
        e.rename_path("/a", "/g"),
        Err(Error::NotADirectory(_))
    ));
    // rename over an existing file replaces it atomically
    e.write_file("/h", b"h").unwrap();
    e.rename_path("/g", "/h").unwrap();
    assert_eq!(e.read_file("/h").unwrap(), b"g");
    // rename onto itself is a no-op
    e.rename_path("/h", "/h").unwrap();
    assert!(matches!(
        e.write_file("/bad\0name", b""),
        Err(Error::InvalidArgument(_))
    ));
    assert!(matches!(
        e.write_file(&format!("/{}", "n".repeat(300)), b""),
        Err(Error::InvalidArgument(_))
    ));
    // sparse write: hole reads as zeros
    let ino = e.resolve("/h").unwrap();
    e.open_file(ino).unwrap();
    e.write(ino, 10_000, b"end").unwrap();
    e.release(ino).unwrap();
    let d = e.read_file("/h").unwrap();
    assert_eq!(d.len(), 10_003);
    assert!(d[1..10_000].iter().all(|&b| b == 0));
    assert!(e.fsck().is_empty());
}

#[test]
fn second_process_is_locked_out() {
    let (_d, root) = fresh_store();
    let _e = open_fast(&root);
    assert!(matches!(
        ohsnap::engine::Engine::open(&root, fast()),
        Err(Error::Busy(_))
    ));
}
