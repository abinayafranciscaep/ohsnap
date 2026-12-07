# Roadmap and good first issues

Each item below is sized to be one GitHub issue and one reviewed PR. Copy them into GitHub Issues with
the labels shown.

| # | Issue | Label | Notes |
|---|---|---|---|
| 1 | **Chunk-level copy-on-write writes.** Stop buffering whole files. Keep dirty byte ranges and re-chunk only the affected region plus neighbours | `perf` `big` | Removes the 4 GiB limit. Needs a property test against the current model |
| 2 | **Group commit.** Batch WAL appends from concurrent writers into one fsync | `perf` | Measure before and after with `ohsnap bench` and criterion |
| 3 | **Snapshots while mounted.** `mkdir <mnt>/.ohsnap/snapshots/NAME` creates a snapshot | `feature` | Design question: how to quiesce open writers |
| 4 | `statfs` should report store usage, not the host disk | `good first issue` | `fuse.rs::statfs` |
| 5 | `ohsnap fsck` subcommand that prints `MetaState::fsck()` | `good first issue` | It already exists in the engine |
| 6 | Hard links (`link`), with `nlink` counting and inode lifetime | `feature` | Changes `Op::Remove` semantics. Update DESIGN §3 |
| 7 | Optional zstd compression per chunk (format v3 + migration) | `feature` `format` | A great second migration to practise the runbook |
| 8 | Compare SHA-256 vs. BLAKE3 in the criterion benchmarks | `good first issue` | Supports the design-doc claim with numbers |
| 9 | Persist session metrics (`metrics.json`) on unmount and show them in `stats` | `good first issue` | |
| 10 | Signed snapshot roots (ties into QuantumVault) | `security` | Closes the "authenticity" gap in THREAT_MODEL |
