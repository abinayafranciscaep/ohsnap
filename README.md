# OhSnap! 📸🦀

[![CI](https://github.com/YOUR-USERNAME/ohsnap/actions/workflows/ci.yml/badge.svg)](https://github.com/YOUR-USERNAME/ohsnap/actions/workflows/ci.yml)

> **A crash-safe, deduplicating, snapshotting filesystem in Rust (FUSE).**
> Because "oh snap" should be what you say when you save the day, not when you lose it.

Mount it like any folder. Underneath, OhSnap! does the following:

* **Content-defined chunking.** A FastCDC-style gear rolling hash cuts files into chunks.
* **Content-addressed, deduplicated storage.** Every chunk is stored once, under its BLAKE3 hash.
* **Write-ahead log with crash recovery.** You can `kill -9` it at any moment and nothing committed is lost.
* **Merkle-tree snapshots.** They are cheap, diffable and verifiable.
* **Hash-verified reads, `scrub` and tamper detection.**
* **A sharded LRU chunk cache** with measured hit rates.
* **A versioned on-disk format** with a crash-safe, resumable v1→v2 migration and a rollback path.

This project is about **storage correctness**: crash safety, integrity and snapshots. It is a companion
to QuantumVault (encryption) and LedgerLite (payments). It does not overlap with them.

---

## Quick start

```bash
# Build (needs Rust: https://rustup.rs)
cargo build --release
alias ohsnap=./target/release/ohsnap

# Use it without FUSE (works on Linux, macOS, WSL)
ohsnap init ./store
ohsnap put ./store /docs/hello.txt ./README.md
ohsnap snapshot create ./store first
echo "changed" | ohsnap put ./store /docs/hello.txt -
ohsnap snapshot diff ./store first HEAD
ohsnap cat ./store /docs/hello.txt --snapshot first
ohsnap scrub ./store
ohsnap stats ./store

# Mount it as a real folder (Linux + FUSE: sudo apt install fuse3)
mkdir mnt && ohsnap mount ./store ./mnt        # Ctrl-C to unmount
```

There are two guided demos: `bash scripts/demo.sh` (no FUSE needed) and `bash scripts/fuse_demo.sh` (real mount).

With **Docker** (any OS):
```bash
docker build --target dev -t ohsnap-dev .
docker run --rm -it --device /dev/fuse --cap-add SYS_ADMIN --security-opt apparmor:unconfined ohsnap-dev
```

## Commands

| Command | What it does |
|---|---|
| `init STORE [--format-version N]` | Create a store (v2 by default; v1 for migration testing) |
| `mount STORE DIR [--threads N]` | Serve the store as a folder through FUSE, with N worker threads |
| `put / cat / ls / mkdir / rm / mv` | Work with files without mounting |
| `import STORE LOCAL_DIR` | Copy a whole directory tree in (handy for dedup experiments) |
| `snapshot create/list/diff/restore/verify/delete` | Merkle snapshots. `HEAD` means "the live filesystem now" |
| `scrub STORE` | Re-hash every chunk on disk and cross-check the metadata. Exits 1 on problems |
| `gc STORE` | Delete chunks nothing refers to |
| `stats STORE` | Dedup ratio, unique data, store size |
| `bench STORE [--mib N]` | Built-in workload: throughput, dedup ratio, cache hit rate |
| `migrate STORE --to N [--verify]` | Upgrade or roll back the on-disk format. Resumable |
| `info STORE` | Format version, layout, state |

## Architecture

```
            Linux kernel VFS                 ohsnap CLI (put/cat/snapshot/scrub/gc/...)
                  │ /dev/fuse                         │
        ┌─────────▼─────────┐                         │
        │  fuse.rs (fuser)  │  N worker threads       │
        └─────────┬─────────┘                         │
                  └──────────────┬────────────────────┘
                       ┌─────────▼──────────┐
                       │     engine.rs      │  per-file write buffers, locking,
                       │                    │  snapshots, scrub, gc, stats
                       └──┬──────────────┬──┘
        metadata path     │              │       data path
   ┌──────────────────────▼───┐     ┌────▼────────────────────────────┐
   │ meta.rs  inode table     │     │ chunker.rs  FastCDC gear hash   │
   │ wal.rs   write-ahead log │     │ store.rs    content-addressed   │
   │ checkpoint (meta.ckpt)   │     │             chunks/xx/<blake3>  │
   │ merkle.rs snapshots      │     │ cache.rs    sharded LRU         │
   └──────────────────────────┘     └─────────────────────────────────┘
```

The write path follows one rule: **data first, then the log, then memory.** Chunks are fsynced into the store.
The metadata change is then appended to the WAL and fsynced, and that append is the commit point. Only after
that is the change applied in memory. If the process crashes at any step, recovery replays the log over the
last checkpoint. See [docs/DESIGN.md](docs/DESIGN.md) for the on-disk layout, the WAL protocol and the
trade-offs.

## Evidence

| Claim | Where it's proven |
|---|---|
| Write-then-read always returns the same bytes | `tests/properties.rs::write_then_read_matches_model` (proptest, random writes, truncates and reopens) |
| Namespace ops match a reference model, including crashes and restores | `tests/properties.rs::namespace_matches_model` |
| Crash at each of 9 injection points leaves the old version or the new version, never a mix | `tests/crash.rs::crash_at_every_point_during_overwrite` |
| Random `kill -9` of a writer, 8 rounds: committed data survives and scrub stays clean | `tests/crash.rs::random_kill9_torture` |
| `kill -9` of a **mounted** filesystem recovers | `tests/fuse_mount.rs::sigkill_while_mounted_recovers` |
| Concurrent writers, readers, renames and snapshots never produce a torn read | `tests/stress.rs` |
| gc racing writers never deletes live data | `tests/stress.rs::gc_racing_with_writers_never_loses_data` |
| A flipped bit is caught on read, by scrub and by snapshot verify. Restoring a damaged snapshot is refused | `tests/snapshots_integrity.rs` |
| v1→v2 migration survives a crash midway, resumes, and can roll back | `tests/migration.rs`, `tests/crash.rs::crash_during_migration_is_resumable` |
| Decoders never panic on garbage. The WAL never accepts a corrupted record | proptest plus 3 libFuzzer targets in `fuzz/` |

**50 tests** run in CI, alongside clippy (`-D warnings`), rustfmt, 60 s of fuzzing per target, and a Docker build.

### Measured numbers

These were measured in the development sandbox (2 vCPU VM). Your numbers will differ. Run `cargo bench` and
`ohsnap bench` to get your own.

| Metric | Result |
|---|---|
| Chunking (FastCDC, 8 KiB average) | **1.9 GiB/s** |
| BLAKE3 hashing | 6.2 GiB/s |
| Write of new data (1 MiB files, fsync off) | 247 MiB/s |
| Write of duplicate data (dedup hit) | **~1.0 GiB/s** (only hashing; nothing is stored) |
| Read, warm cache vs. cold (hash-verified from disk) | **6.3 GiB/s** vs. 1.2 GiB/s |
| `ohsnap bench` 64 MiB, fsync **on**, half the files are edited copies | 20–28 MiB/s write, **1.98x dedup** |
| Cache hit rate in the same workload, 8 MiB vs. 64 MiB cache | 49.7% vs. **83.2%** |
| Snapshot of 64 files: first snapshot vs. unchanged second snapshot | 25 ms vs. **0.5 ms** (Merkle reuse) |
| 1-byte insert into a 4 MiB file: chunks that change | **1.04 on average** (`examples/cdc_resync.rs`) |
| Fuzzing | ~117 million inputs across 3 targets, 0 crashes |

## Project layout

```
src/
  chunker.rs   content-defined chunking         cache.rs    sharded LRU (hand-written)
  hash.rs      BLAKE3 ids                        store.rs    content-addressed chunk store
  meta.rs      inode table + deterministic Ops   wal.rs      write-ahead log
  merkle.rs    snapshots, diff, verify, restore  format.rs   versioned header
  migrate.rs   v1<->v2 migration                 engine.rs   the filesystem (thread-safe)
  fuse.rs      fuser adapter                     fault.rs    crash-injection points
  main.rs      CLI
tests/         property, crash, stress, snapshot/integrity, migration, FUSE tests
benches/       criterion benchmarks             fuzz/       cargo-fuzz targets
docs/          DESIGN, THREAT_MODEL, MIGRATION, TESTING, LEARNING_LOG, AI_USE_LOG, ROADMAP
```

## Known limitations

These are deliberate scope cuts for v0.1. Each one has a roadmap entry.

* An open file is buffered **whole** in memory until it is flushed or closed, so the size limit is 4 GiB.
* Snapshots, restore, scrub and gc run while the store is **unmounted**, because the store lock is exclusive.
* There are no hard links, xattrs or device nodes. Inode numbers are renumbered after a restore.
* There is one global metadata lock. Data hashing and I/O run in parallel, but commits are serialised and
  each commit does its own fsync, with no group commit.
* Integrity is not authenticity. See [docs/THREAT_MODEL.md](docs/THREAT_MODEL.md).

## Docs

* [Design doc: on-disk layout, WAL protocol, trade-offs](docs/DESIGN.md)
* [Threat model](docs/THREAT_MODEL.md)
* [Migration runbook and rollback plan](docs/MIGRATION.md)
* [Testing guide](docs/TESTING.md)
* [Roadmap / good first issues](docs/ROADMAP.md)
* [Learning log](docs/LEARNING_LOG.md) · [AI use log](docs/AI_USE_LOG.md)
* [Contributing (PR workflow)](CONTRIBUTING.md)

## License

MIT
