# Threat model

This document is deliberately short. It covers what OhSnap! defends against and, just as importantly,
what it does not.

## Assets

1. **File contents and metadata** in a store: correctness and availability.
2. **Snapshots**: the ability to get back an exact past state.

## Threats and mitigations

| # | Threat | Mitigation | Residual risk |
|---|---|---|---|
| T1 | Crash or power loss mid-write leaves half-written state | WAL with an fsync'd commit point, atomic renames, directory fsyncs, checkpoint + LSN-idempotent replay, torn-tail truncation | Depends on the disk honouring fsync. A drive that lies about flushes can still lose data |
| T2 | Silent corruption (bit rot, bad sectors, a stray tool editing `chunks/`) | Every read re-hashes (BLAKE3). `scrub` re-hashes everything. `snapshot verify` re-hashes a whole snapshot | No redundancy: corruption is **detected, not repaired**. Recover from a backup or an older snapshot that doesn't share the damaged chunk |
| T3 | Corrupt or malicious metadata files crash the program (DoS) | All decoders are bounds-checked and length-capped (`codec::MAX_LEN`). Proptested and fuzzed (~117M inputs) | Extremely large *valid* stores can still use a lot of RAM (the whole inode table is in memory) |
| T4 | Path traversal or odd names (`..`, `/`, NUL, very long names) | `validate_name` rejects them before they reach the log | |
| T5 | Two processes open the same store and corrupt it | `flock` on `LOCK`. A second opener gets `Busy` | `flock` is advisory. A process that ignores it (e.g. `rm -rf chunks/`) is not stopped |
| T6 | Other local users read the mount | Mounted without `allow_other` by default (owner-only), with `default_permissions` so the kernel enforces mode bits | Anyone with read access to the **store directory** can read the raw chunks. Use filesystem permissions on the store |
| T7 | Upgrade goes wrong and destroys data | Versioned header, migration state flag, verify-before-flip, resumable, rollback path, refusal to open newer formats | Run `scrub` and take a backup first (see MIGRATION.md) |
| T8 | gc deletes data that is still needed | gc refuses to run if any snapshot can't be fully read. `gc_guard` prevents the race with concurrent writers | |

## Explicitly out of scope

* **Authenticity against an attacker who can write the store.** Hashes detect *accidental* change. An
  attacker who can write to the store can replace a chunk **and** rewrite the metadata that points to it,
  and OhSnap! will happily verify the new, consistent state. Defending against this needs a secret: a MAC
  over the root, a signed snapshot root, or encryption with authentication. That is QuantumVault's job.
  A cheap partial mitigation today is to record a snapshot's 32-byte root (`snapshot list`) somewhere
  safe. If `snapshot verify` passes and the root matches your record, the snapshot is exactly what you
  saved.
* **Confidentiality.** Data is stored in plaintext.
* **Side channels.** Dedup leaks whether content already exists, through timing and space use. This is a
  known issue for any deduplicating store shared between mutually distrusting users. OhSnap! is
  single-user.
