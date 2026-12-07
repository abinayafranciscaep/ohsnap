//! On-disk format versioning: v1 -> v2 upgrade, rollback, resume, and
//! refusal to open newer or half-migrated stores.

mod common;

use common::*;
use ohsnap::engine::Engine;
use ohsnap::format::{Header, State};
use ohsnap::migrate::{migrate, MigrateOptions};
use ohsnap::store::Layout;

fn populate(root: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    let e = open_fast(root);
    let files: Vec<_> = (0..40)
        .map(|i| {
            (
                format!("/data/{}/f{i}", i % 4),
                rand_bytes(i, 30_000 + i as usize * 1000),
            )
        })
        .collect();
    for (p, d) in &files {
        e.write_file(p, d).unwrap();
    }
    e.snapshot_create("pre-migration").unwrap();
    files
}

fn check_all(root: &std::path::Path, files: &[(String, Vec<u8>)], layout: Layout) {
    let e = open_fast(root);
    assert_eq!(e.store().layout(), layout);
    for (p, d) in files {
        assert_eq!(&e.read_file(p).unwrap(), d, "{p}");
    }
    assert!(e
        .snapshot_verify("pre-migration")
        .unwrap()
        .errors
        .is_empty());
    assert!(e.scrub().unwrap().is_clean());
}

#[test]
fn upgrade_v1_to_v2_then_roll_back() {
    let (_d, root) = fresh_store_v(1);
    let files = populate(&root);
    check_all(&root, &files, Layout::Flat);

    let r = migrate(
        &root,
        2,
        &MigrateOptions {
            verify: true,
            stop_after: None,
        },
    )
    .unwrap();
    assert!(r.moved > 40);
    assert_eq!(Header::read(&root).unwrap(), Header::new(2));
    check_all(&root, &files, Layout::FanOut);
    // chunks/ now contains only 2-hex-char fan-out directories
    for ent in std::fs::read_dir(root.join("chunks")).unwrap() {
        let ent = ent.unwrap();
        assert!(ent.file_type().unwrap().is_dir() && ent.file_name().len() == 2);
    }

    // Running it again is a no-op.
    assert!(
        migrate(&root, 2, &MigrateOptions::default())
            .unwrap()
            .nothing_to_do
    );

    // Rollback plan: migrate back down.
    migrate(
        &root,
        1,
        &MigrateOptions {
            verify: true,
            stop_after: None,
        },
    )
    .unwrap();
    assert_eq!(Header::read(&root).unwrap(), Header::new(1));
    check_all(&root, &files, Layout::Flat);
}

#[test]
fn interrupted_upgrade_can_resume_or_roll_back() {
    let (_d, root) = fresh_store_v(1);
    let files = populate(&root);

    let r = migrate(
        &root,
        2,
        &MigrateOptions {
            verify: false,
            stop_after: Some(25),
        },
    )
    .unwrap();
    assert!(r.stopped_early);
    assert_eq!(
        Header::read(&root).unwrap().state,
        State::Migrating { to: 2 }
    );
    assert!(
        Engine::open(&root, fast()).is_err(),
        "half-migrated store must not open"
    );

    // Option A: roll back instead of finishing.
    migrate(&root, 1, &MigrateOptions::default()).unwrap();
    check_all(&root, &files, Layout::Flat);

    // Option B: interrupt again and this time finish.
    migrate(
        &root,
        2,
        &MigrateOptions {
            verify: false,
            stop_after: Some(10),
        },
    )
    .unwrap();
    let r = migrate(&root, 2, &MigrateOptions::default()).unwrap();
    assert!(r.resumed);
    check_all(&root, &files, Layout::FanOut);
}

#[test]
fn migration_with_verify_refuses_to_carry_corruption() {
    let (_d, root) = fresh_store_v(1);
    populate(&root);
    // Corrupt one chunk file in the v1 layout.
    let victim = std::fs::read_dir(root.join("chunks"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut b = std::fs::read(&victim).unwrap();
    b[0] ^= 1;
    std::fs::write(&victim, b).unwrap();
    let err = migrate(
        &root,
        2,
        &MigrateOptions {
            verify: true,
            stop_after: None,
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("corrupt"), "{err}");
    // Header was not flipped to v2.
    assert_eq!(Header::read(&root).unwrap().version, 1);
}

#[test]
fn newer_format_is_refused() {
    let (_d, root) = fresh_store();
    Header::new(99).write(&root).unwrap();
    let err = Engine::open(&root, fast()).err().unwrap();
    assert!(err.to_string().contains("v99"), "{err}");
}
