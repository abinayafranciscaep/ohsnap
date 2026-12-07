# Learning log

Notes on unfamiliar systems learned while building OhSnap!. Each entry records what I thought, what is
actually true, and how I found out.

> **For me (delete when done):** the entries below are a **study list** pre-filled with the facts this
> codebase depends on. For each one, read the linked code, try it yourself, and rewrite the entry in your
> own words with what *you* observed. An interviewer will ask about these.

## POSIX filesystem semantics

| Topic | The fact | Where it matters in the code | Status |
|---|---|---|---|
| `rename()` is atomic and replaces the target | Readers see the old file or the new one, never neither | `store.rs` chunk install, `format::atomic_write`, `stress.rs` shared-file test | ☐ studied |
| `rename()` is not durable until the **directory** is fsynced | Data fsync is not enough after a power cut | `format::sync_dir` | ☐ |
| `rmdir` of a non-empty dir → ENOTEMPTY. Moving a dir into its own subtree → EINVAL | | `meta.rs::check` | ☐ |
| `O_TRUNC` arrives in `open` flags, not as a separate `setattr` | | `fuse.rs::open` | ☐ |
| `close()` → FUSE `flush`. The last close → `release`. `fsync()` → `fsync` | Where to commit buffered writes | `fuse.rs` | ☐ |
| Sparse writes: bytes in a hole read as zeros | | `posix_edge_cases` test | ☐ |
| `nlink` of a directory = 2 + number of subdirectories | `find` uses it | `engine.rs::attr_of` | ☐ |

## FUSE and fuser

| Topic | The fact | Status |
|---|---|---|
| The kernel caches attrs and entries for the TTL we return (1 s here) | ☐ |
| `default_permissions` makes the kernel enforce mode bits, so the filesystem doesn't have to | ☐ |
| fuser 0.19 calls handlers via `&self` from `n_threads` workers, so the filesystem must be `Sync` | ☐ |
| A killed FUSE process leaves a dead mount ("Transport endpoint is not connected"). Fix it with `fusermount -u` | ☐ |

## Storage and crash consistency

| Topic | The fact | Status |
|---|---|---|
| Write-ahead logging: log, fsync, then apply. Replay must be idempotent (LSN check) | ☐ |
| Why only the WAL tail can be torn (fsync before the next append) | ☐ |
| Content-defined chunking vs. fixed blocks (measure it: `examples/cdc_resync.rs`) | ☐ |
| Merkle trees: equal hash ⇒ equal subtree, which gives cheap snapshots and fast diffs | ☐ |

## Entries

### YYYY-MM-DD: (title)
* **What I expected:**
* **What actually happens:**
* **How I found out:** (test, man page, experiment)
