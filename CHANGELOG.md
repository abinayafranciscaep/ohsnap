# Changelog

## 0.1.0 (2026-12-07)
* FUSE filesystem with multi-threaded handlers (fuser 0.19).
* FastCDC-style content-defined chunking, BLAKE3 content addressing, deduplication.
* Write-ahead log, checkpoints, crash recovery with torn-tail handling.
* Merkle-tree snapshots: create, list, diff, restore, verify, delete.
* Hash-verified reads, `scrub`, `gc`, sharded LRU cache, `stats` and `bench`.
* On-disk format v2 (fan-out) with a resumable v1→v2 migration and a rollback path.
* 50 tests (unit, proptest, crash injection, stress, FUSE), 3 fuzz targets, criterion benches, CI, Docker.
