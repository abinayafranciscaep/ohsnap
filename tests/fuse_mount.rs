//! End-to-end tests through a real FUSE mount.
//!
//! These need Linux, /dev/fuse and fusermount, so they only run when
//! `OHSNAP_FUSE_TESTS=1` is set (CI and the Docker image set it):
//!
//!     OHSNAP_FUSE_TESTS=1 cargo test --test fuse_mount

#![cfg(feature = "fuse")]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::*;

const BIN: &str = env!("CARGO_BIN_EXE_ohsnap");

fn enabled() -> bool {
    std::env::var("OHSNAP_FUSE_TESTS").as_deref() == Ok("1")
}

struct Mount {
    child: Child,
    mnt: PathBuf,
}

impl Mount {
    fn new(store: &Path, mnt: &Path) -> Self {
        fs::create_dir_all(mnt).unwrap();
        let child = Command::new(BIN)
            .args([
                "mount",
                store.to_str().unwrap(),
                mnt.to_str().unwrap(),
                "--threads",
                "4",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let canon = fs::canonicalize(mnt).unwrap();
        let start = Instant::now();
        loop {
            let mounts = fs::read_to_string("/proc/mounts").unwrap();
            if mounts
                .lines()
                .any(|l| l.split(' ').nth(1) == Some(canon.to_str().unwrap()))
            {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "mount did not appear"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        Mount {
            child,
            mnt: mnt.to_path_buf(),
        }
    }

    fn unmount(mut self) {
        let ok = Command::new("fusermount3")
            .arg("-u")
            .arg(&self.mnt)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
            || Command::new("fusermount")
                .arg("-u")
                .arg(&self.mnt)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
        assert!(ok, "unmount failed");
        let st = self.child.wait().unwrap();
        assert!(st.success(), "mount process exited with {st}");
    }
}

#[test]
fn posix_operations_through_the_mount() {
    if !enabled() {
        eprintln!("skipped (set OHSNAP_FUSE_TESTS=1)");
        return;
    }
    let (d, store) = fresh_store();
    let mnt = d.path().join("mnt");
    let m = Mount::new(&store, &mnt);

    fs::create_dir_all(mnt.join("a/b")).unwrap();
    let big = rand_bytes(5, 5 << 20);
    fs::write(mnt.join("a/b/big.bin"), &big).unwrap();
    assert_eq!(fs::read(mnt.join("a/b/big.bin")).unwrap(), big);
    fs::copy(mnt.join("a/b/big.bin"), mnt.join("copy.bin")).unwrap();
    fs::rename(mnt.join("copy.bin"), mnt.join("a/moved.bin")).unwrap();
    fs::copy(mnt.join("a/b/big.bin"), mnt.join("dup.bin")).unwrap(); // stays a duplicate
    std::os::unix::fs::symlink("b/big.bin", mnt.join("a/link")).unwrap();
    assert_eq!(
        fs::read_link(mnt.join("a/link")).unwrap(),
        PathBuf::from("b/big.bin")
    );
    assert_eq!(fs::read(mnt.join("a/link")).unwrap().len(), big.len());
    assert!(fs::remove_dir(mnt.join("a")).is_err()); // not empty
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = fs::OpenOptions::new()
            .write(true)
            .open(mnt.join("a/moved.bin"))
            .unwrap();
        f.seek(SeekFrom::Start(100)).unwrap();
        f.write_all(b"PATCHED").unwrap();
        f.set_len(1000).unwrap();
    }
    let patched = fs::read(mnt.join("a/moved.bin")).unwrap();
    assert_eq!(patched.len(), 1000);
    assert_eq!(&patched[100..107], b"PATCHED");

    // Parallel writers through the kernel exercise the multi-threaded handlers.
    let handles: Vec<_> = (0..8u64)
        .map(|t| {
            let p = mnt.join(format!("par{t}.bin"));
            std::thread::spawn(move || {
                let data = rand_bytes(100 + t, 700_000);
                fs::write(&p, &data).unwrap();
                assert_eq!(fs::read(&p).unwrap(), data);
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let mut names: Vec<_> = fs::read_dir(&mnt)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names.len(), 10);
    m.unmount();

    // Everything is in the store after unmount, and dedup worked.
    let e = open_fast(&store);
    assert_eq!(e.read_file("/a/b/big.bin").unwrap(), big);
    assert!(e.fsck().is_empty());
    assert!(e.scrub().unwrap().is_clean());
    let s = e.stats().unwrap();
    assert!(
        s.dedup_ratio > 1.4,
        "dup.bin should have been deduplicated: {s:?}"
    );
}

#[test]
fn sigkill_while_mounted_recovers() {
    if !enabled() {
        return;
    }
    let (d, store) = fresh_store();
    let mnt = d.path().join("mnt");
    let mut m = Mount::new(&store, &mnt);
    for i in 0..20 {
        let p = mnt.join(format!("f{i}"));
        fs::write(&p, rand_bytes(i, 50_000)).unwrap(); // close() = flush = committed
    }
    m.child.kill().unwrap(); // SIGKILL the filesystem process
    m.child.wait().unwrap();
    let _ = Command::new("fusermount")
        .args(["-u", "-z"])
        .arg(&mnt)
        .status();

    let e = open_fast(&store);
    for i in 0..20 {
        assert_eq!(
            e.read_file(&format!("/f{i}")).unwrap(),
            rand_bytes(i, 50_000),
            "f{i} lost after kill -9"
        );
    }
    assert!(e.scrub().unwrap().is_clean());
}
