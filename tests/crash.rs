//! Crash-injection tests.
//!
//! These run the real `ohsnap` binary as a child process and make it die
//! mid-operation, either at a precise crash point (`OHSNAP_CRASH_AT`, which
//! calls `abort()`) or at a random moment (`SIGKILL`). Then they reopen the
//! store and check three things:
//!
//! 1. **Atomicity**: every file holds exactly one complete version, never a
//!    mix of old and new bytes.
//! 2. **Durability**: anything the process reported as committed survived.
//! 3. **Integrity**: `fsck` and `scrub` find nothing wrong.

mod common;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use common::*;
use ohsnap::engine::{Engine, Options};
use ohsnap::testkit::{torture_content, torture_path, TORTURE_SLOTS};

const BIN: &str = env!("CARGO_BIN_EXE_ohsnap");

fn ohsnap(args: &[&str]) -> Command {
    let mut c = Command::new(BIN);
    c.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    c
}

fn assert_healthy(root: &Path) -> Engine {
    let e = Engine::open(root, Options::default()).expect("store must reopen after a crash");
    let fsck = e.fsck();
    assert!(fsck.is_empty(), "fsck problems: {fsck:?}");
    let scrub = e.scrub().unwrap();
    assert!(scrub.is_clean(), "scrub problems: {scrub:?}");
    e
}

/// For each crash point: overwrite a file, crash there, and check that the
/// file is entirely old or entirely new, and which one.
#[test]
fn crash_at_every_point_during_overwrite() {
    // (crash point, should the new content have survived?)
    let cases = [
        ("chunk_after_tmp_write", false),
        ("chunk_after_rename", false),
        ("wal_before_append", false),
        ("wal_torn_write", false),
        ("wal_after_append", true), // logged = committed, even though never applied
        ("apply_after", true),
        ("checkpoint_after_tmp", true),
        ("checkpoint_after_rename", true),
        ("checkpoint_before_wal_reset", true),
    ];
    for (point, new_survives) in cases {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let root_s = root.to_str().unwrap();
        let old = rand_bytes(1, 150_000);
        let new = rand_bytes(2, 170_000);
        std::fs::write(dir.path().join("old"), &old).unwrap();
        std::fs::write(dir.path().join("new"), &new).unwrap();

        assert!(ohsnap(&["init", root_s]).status().unwrap().success());
        assert!(ohsnap(&[
            "put",
            root_s,
            "/x",
            dir.path().join("old").to_str().unwrap()
        ])
        .status()
        .unwrap()
        .success());

        let out = ohsnap(&[
            "put",
            root_s,
            "/x",
            dir.path().join("new").to_str().unwrap(),
        ])
        .env(ohsnap::fault::ENV, point)
        .output()
        .unwrap();
        assert!(
            !out.status.success(),
            "{point}: process should have crashed"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("injected crash"),
            "{point}: crash point not reached"
        );

        let e = assert_healthy(&root);
        let got = e.read_file("/x").unwrap();
        if new_survives {
            assert!(got == new, "{point}: committed write was lost");
        } else {
            assert!(got == old, "{point}: uncommitted write became visible");
        }
        if point == "wal_torn_write" {
            assert!(
                e.recovery().torn_bytes > 0,
                "torn tail should have been detected"
            );
        }
    }
}

/// Crash while creating files in a new directory tree (several ops).
#[test]
fn crash_mid_tree_creation_leaves_a_prefix() {
    for nth in 1..=6 {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let root_s = root.to_str().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("a/b")).unwrap();
        for (i, f) in ["a/1", "a/2", "a/b/3", "a/b/4"].iter().enumerate() {
            std::fs::write(src.join(f), rand_bytes(i as u64, 20_000)).unwrap();
        }
        assert!(ohsnap(&["init", root_s]).status().unwrap().success());
        let point = format!("wal_after_append:{nth}");
        let out = ohsnap(&["import", root_s, src.to_str().unwrap()])
            .env(ohsnap::fault::ENV, &point)
            .output()
            .unwrap();
        assert!(!out.status.success());
        let e = assert_healthy(&root);
        let (_dirs, files) = snapshot_tree(&e);
        // Whatever files exist must have complete, correct content (or be
        // empty: created but content op not yet logged).
        for (p, data) in files {
            let want = std::fs::read(src.join(p.trim_start_matches('/'))).unwrap();
            assert!(
                data.is_empty() || data == want,
                "{p} has partial content after crash at {point}"
            );
        }
    }
}

/// Kill -9 a writer at random moments, many times, on the same store.
#[test]
fn random_kill9_torture() {
    let (_d, root) = fresh_store();
    let root_s = root.to_str().unwrap().to_string();
    let mut baseline: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
    let rounds = 8;
    for round in 0..rounds {
        let seed = 1000 + round;
        let mut child = ohsnap(&["torture", &root_s, "--seed", &seed.to_string()])
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let reader = std::thread::spawn(move || {
            let mut last: Option<u64> = None;
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some(n) = line.strip_prefix("COMMITTED ") {
                    last = Some(n.parse().unwrap());
                }
            }
            last
        });
        // Vary the kill time so we land in different phases of the write path.
        std::thread::sleep(Duration::from_millis(60 + (round * 97) % 400));
        child.kill().unwrap(); // SIGKILL
        child.wait().unwrap();
        let last = reader.join().unwrap();

        let e = assert_healthy(&root);
        for slot in 0..TORTURE_SLOTS {
            let path = torture_path(slot);
            let actual = e.read_file(&path).ok();
            let committed = last.and_then(|l| (0..=l).rev().find(|j| j % TORTURE_SLOTS == slot));
            let in_flight = last.map(|l| l + 1).unwrap_or(0);
            let mut allowed: Vec<Option<Vec<u8>>> = Vec::new();
            match committed {
                Some(j) => allowed.push(Some(torture_content(seed, j))),
                None => allowed.push(baseline.get(&slot).cloned()),
            }
            if in_flight % TORTURE_SLOTS == slot {
                allowed.push(Some(torture_content(seed, in_flight)));
                if allowed[0].is_none() {
                    // A brand-new file: "create" may have committed before
                    // "set content" (two ops), exactly like open(O_CREAT)
                    // followed by a crash on any POSIX filesystem.
                    allowed.push(Some(Vec::new()));
                }
            }
            assert!(
                allowed.contains(&actual),
                "round {round}: slot {slot} has unexpected content (last committed {last:?}, len {:?})",
                actual.as_ref().map(|a| a.len())
            );
            if let Some(a) = actual {
                baseline.insert(slot, a);
            }
        }
    }
}

/// A crash in the middle of a format migration must be resumable, and the
/// store must refuse normal use until it is.
#[test]
fn crash_during_migration_is_resumable() {
    let (_d, root) = fresh_store_v(1);
    let root_s = root.to_str().unwrap();
    {
        let e = Engine::open(&root, Options::default()).unwrap();
        for i in 0..30 {
            e.write_file(&format!("/m/f{i}"), &rand_bytes(i, 40_000))
                .unwrap();
        }
        e.snapshot_create("before-upgrade").unwrap();
    }
    let out = ohsnap(&["migrate", root_s, "--to", "2"])
        .env(ohsnap::fault::ENV, "migrate_mid:20")
        .output()
        .unwrap();
    assert!(!out.status.success());

    // Normal open is refused with a helpful message.
    let err = Engine::open(&root, Options::default())
        .err()
        .expect("must refuse a half-migrated store");
    assert!(err.to_string().contains("migrate"), "{err}");

    // Re-running finishes the job.
    let out = ohsnap(&["migrate", root_s, "--to", "2"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("resumed"));

    let e = assert_healthy(&root);
    assert_eq!(e.store().layout(), ohsnap::store::Layout::FanOut);
    for i in 0..30 {
        assert_eq!(
            e.read_file(&format!("/m/f{i}")).unwrap(),
            rand_bytes(i, 40_000)
        );
    }
    assert!(e
        .snapshot_verify("before-upgrade")
        .unwrap()
        .errors
        .is_empty());
}
