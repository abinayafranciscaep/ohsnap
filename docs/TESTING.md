# Testing guide

```bash
cargo test                                   # everything except the real-FUSE tests (~15 s)
OHSNAP_FUSE_TESTS=1 cargo test --test fuse_mount   # real mounts (Linux + fuse3)
cargo test --no-default-features             # the portable core, without FUSE
cargo bench                                  # criterion; report in target/criterion/report/index.html
cargo run --release --example cdc_resync     # chunk-boundary stability experiment
```

## What each suite proves

| File | Kind | Proves |
|---|---|---|
| `src/**` `#[cfg(test)]` | unit (20) | codec, LRU eviction, header checksum, WAL torn tail, store tamper detection, op encoding, rename-cycle rejection |
| `tests/properties.rs` | proptest (11) | write→read equals a `Vec<u8>` model under random writes, truncates and reopens. The namespace matches a model under random ops, **simulated crashes and snapshot restores**. Chunker invariants. Decoders never panic. A truncated WAL yields a prefix. A bit-flipped WAL never yields a wrong record |
| `tests/crash.rs` | crash injection (4) | the real binary `abort()`s at 9 points and is SIGKILLed at random. Old/new atomicity, durability of committed writes, clean fsck and scrub, resumable migration |
| `tests/stress.rs` | concurrency (2) | 4 writers, 3 verifying readers, a rename thread and a snapshot thread on one engine: no torn reads, no lost final writes, every mid-chaos snapshot verifies. gc in a tight loop against writers loses nothing |
| `tests/snapshots_integrity.rs` | integration (7) | diff/restore, snapshot cost (0 new objects when unchanged, ≤4 for a one-file change), dedup ratio, tamper detection on read/scrub/verify, gc keeps snapshot data, POSIX edge cases, cross-process lock |
| `tests/migration.rs` | integration (4) | upgrade, rollback, resume, corruption refusal, newer-format refusal |
| `tests/fuse_mount.rs` | end-to-end (2) | real kernel mount with `std::fs`: mkdir, write, copy, rename, symlink, seek+patch, truncate, 8 parallel writers. SIGKILL of a mounted filesystem recovers |

## Fuzzing

```bash
rustup toolchain install nightly && cargo install cargo-fuzz
cargo +nightly fuzz run chunker   -- -max_total_time=300
cargo +nightly fuzz run decoders  -- -max_total_time=300
cargo +nightly fuzz run wal_scan  -- -max_total_time=300
```

If you only have stable Rust, `RUSTC_BOOTSTRAP=1 cargo fuzz run <target> --sanitizer none` works too.
That is how the initial ~117 million runs were done.

Targets:
* `chunker`: reassembly, bounds and determinism for any input.
* `decoders`: every on-disk decoder must survive garbage, and anything that decodes must round-trip.
* `wal_scan`: recovery never panics, LSNs increase, and re-framing what was recovered reproduces exactly the good prefix.

## Reproducing a crash test by hand

```bash
ohsnap init /tmp/s && ohsnap put /tmp/s /x ./old.bin
OHSNAP_CRASH_AT=wal_torn_write ohsnap put /tmp/s /x ./new.bin   # aborts
ohsnap scrub /tmp/s      # "recovered after an unclean shutdown ... discarded N bytes of torn log tail"
ohsnap cat /tmp/s /x | cmp - ./old.bin && echo "old version, as expected"
```

Crash points are listed in `src/fault.rs`. Use `name:N` to crash on the Nth hit.
