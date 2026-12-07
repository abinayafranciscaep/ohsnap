//! Concurrency stress test: many threads hammering one engine at once.
//!
//! * writer threads overwrite their own files with self-checking content
//! * reader threads read random files and verify every byte they see
//! * a rename thread fights over one shared name (atomic replace)
//! * a snapshot thread takes snapshots while all of that is happening
//!
//! A reader must never see a torn file (half old version, half new), and at
//! the end the metadata must pass fsck and the chunks must pass scrub.

mod common;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use ohsnap::engine::Engine;
use ohsnap::error::Error;

const WRITERS: u64 = 4;
const FILES_PER_WRITER: u64 = 4;

/// Content that proves its own integrity: [writer, version, len] + body + blake3(body).
fn make(writer: u64, version: u64) -> Vec<u8> {
    let len = 1000 + ((writer * 7919 + version * 104_729) % 120_000) as usize;
    let mut v = Vec::with_capacity(len + 56);
    v.extend_from_slice(&writer.to_le_bytes());
    v.extend_from_slice(&version.to_le_bytes());
    v.extend_from_slice(&(len as u64).to_le_bytes());
    v.extend_from_slice(&rand_bytes(writer << 32 | version, len));
    let h = blake3::hash(&v);
    v.extend_from_slice(h.as_bytes());
    v
}

fn check(data: &[u8]) -> Result<(u64, u64), String> {
    if data.len() < 56 {
        return Err(format!("too short: {}", data.len()));
    }
    let (body, h) = data.split_at(data.len() - 32);
    if blake3::hash(body).as_bytes() != h {
        return Err("torn or corrupt read".into());
    }
    Ok((
        u64::from_le_bytes(body[0..8].try_into().unwrap()),
        u64::from_le_bytes(body[8..16].try_into().unwrap()),
    ))
}

/// Read a whole file with ONE engine read call (one consistent chunk list).
fn read_once(e: &Engine, path: &str) -> Result<Vec<u8>, Error> {
    let ino = e.resolve(path)?;
    e.read(ino, 0, 64 << 20)
}

#[test]
fn parallel_readers_writers_renames_and_snapshots() {
    let (_d, root) = fresh_store();
    let e = Arc::new(open_fast(&root));
    let stop = Arc::new(AtomicBool::new(false));
    let reads_ok = Arc::new(AtomicU64::new(0));
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut handles = Vec::new();

    for w in 0..WRITERS {
        let e = e.clone();
        handles.push(std::thread::spawn(move || {
            let mut version = 0;
            while Instant::now() < deadline {
                for f in 0..FILES_PER_WRITER {
                    e.write_file(&format!("/w{w}/f{f}"), &make(w, version))
                        .unwrap();
                }
                version += 1;
            }
            version - 1 // last version written to every file
        }));
    }

    let mut readers = Vec::new();
    for r in 0..3u64 {
        let (e, stop, ok) = (e.clone(), stop.clone(), reads_ok.clone());
        readers.push(std::thread::spawn(move || {
            let mut i = r;
            while !stop.load(Ordering::Relaxed) {
                i = i
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let (w, f) = ((i >> 33) % WRITERS, (i >> 40) % FILES_PER_WRITER);
                match read_once(&e, &format!("/w{w}/f{f}")) {
                    Ok(d) => {
                        let (ww, _v) = check(&d)
                            .unwrap_or_else(|m| panic!("reader saw bad data in /w{w}/f{f}: {m}"));
                        assert_eq!(ww, w);
                        ok.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(Error::NotFound(_)) => {} // not created yet
                    Err(e) => panic!("read error: {e}"),
                }
                // The shared file is replaced atomically by renames: always valid.
                if let Ok(d) = read_once(&e, "/shared/current") {
                    if !d.is_empty() {
                        check(&d).unwrap_or_else(|m| panic!("bad shared file: {m}"));
                    }
                }
            }
        }));
    }

    {
        let (e, stop) = (e.clone(), stop.clone());
        readers.push(std::thread::spawn(move || {
            let mut n = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let tmp = format!("/shared/tmp{}", n % 3);
                e.write_file(&tmp, &make(99, n)).unwrap();
                e.rename_path(&tmp, "/shared/current").unwrap();
                n += 1;
            }
        }));
    }

    {
        let (e, stop) = (e.clone(), stop.clone());
        readers.push(std::thread::spawn(move || {
            let mut n = 0;
            while !stop.load(Ordering::Relaxed) {
                e.snapshot_create(&format!("auto{n}")).unwrap();
                n += 1;
                std::thread::sleep(Duration::from_millis(150));
            }
        }));
    }

    let last_versions: Vec<u64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    stop.store(true, Ordering::Relaxed);
    for h in readers {
        h.join().unwrap();
    }

    assert!(reads_ok.load(Ordering::Relaxed) > 100, "readers barely ran");
    assert!(e.fsck().is_empty(), "{:?}", e.fsck());
    for (w, &v) in last_versions.iter().enumerate() {
        for f in 0..FILES_PER_WRITER {
            let d = e.read_file(&format!("/w{w}/f{f}")).unwrap();
            assert_eq!(
                check(&d).unwrap(),
                (w as u64, v),
                "lost the final write to /w{w}/f{f}"
            );
        }
    }
    // Every snapshot taken mid-chaos must be internally consistent.
    for s in e.snapshot_list() {
        let r = e.snapshot_verify(&s.name).unwrap();
        assert!(
            r.errors.is_empty(),
            "snapshot {} damaged: {:?}",
            s.name,
            r.errors
        );
        if let Ok(d) = e.snapshot_read(&s.name, "/w0/f0") {
            check(&d).unwrap();
        }
    }
    let scrub = e.scrub().unwrap();
    assert!(scrub.is_clean(), "{scrub:?}");

    // And it all survives a reopen.
    drop(Arc::try_unwrap(e).ok().expect("all threads joined"));
    let e = open_fast(&root);
    assert!(e.fsck().is_empty());
    println!("reads verified: {}", reads_ok.load(Ordering::Relaxed));
}

#[test]
fn gc_racing_with_writers_never_loses_data() {
    let (_d, root) = fresh_store();
    let e = Arc::new(open_fast(&root));
    let deadline = Instant::now() + Duration::from_secs(2);
    let writers: Vec<_> = (0..3u64)
        .map(|w| {
            let e = e.clone();
            std::thread::spawn(move || {
                let mut v = 0;
                while Instant::now() < deadline {
                    e.write_file(&format!("/g{w}"), &make(w, v)).unwrap();
                    v += 1;
                }
                v - 1
            })
        })
        .collect();
    let gcer = {
        let e = e.clone();
        std::thread::spawn(move || {
            let mut runs = 0;
            while Instant::now() < deadline {
                e.gc().unwrap();
                runs += 1;
            }
            runs
        })
    };
    let finals: Vec<u64> = writers.into_iter().map(|h| h.join().unwrap()).collect();
    assert!(gcer.join().unwrap() > 0);
    for (w, v) in finals.into_iter().enumerate() {
        assert_eq!(
            check(&e.read_file(&format!("/g{w}")).unwrap()).unwrap(),
            (w as u64, v)
        );
    }
    assert!(e.scrub().unwrap().is_clean());
}
