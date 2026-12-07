# OhSnap! design doc

Status: implemented in v0.1. This doc describes the code as it is, not as it might be someday.

## 1. Goals and non-goals

**Goals**
1. **Crash safety.** After a crash at any instant, the store reopens consistent. Every operation that was
   acknowledged (committed) is present. No file contains a mix of two versions.
2. **Integrity.** Silent corruption (bit rot, a bad disk, a stray `dd`) is never returned as data. Every
   read is verified, and `scrub` finds corruption proactively.
3. **Cheap snapshots.** The cost of a snapshot is proportional to what changed, not to the total size.
   Snapshots can be diffed and verified.
4. **Space efficiency.** Identical content is stored once, including content that has shifted inside a file.
5. **Safe evolution.** The on-disk format is versioned, and an upgrade can be interrupted, resumed or rolled back.

**Non-goals for v0.1**
* High write throughput at the cost of the above.
* Confidentiality, which belongs to QuantumVault.
* Multi-writer and networked access.
* Full POSIX: no hard links, xattrs, ACLs or device nodes.

## 2. On-disk layout

```
store/
├── HEADER          24 bytes: magic, format version, state, crc32
├── LOCK            flock()ed by whichever process has the store open
├── meta.ckpt       full metadata checkpoint (atomic replace)
├── wal.log         write-ahead log of ops since the checkpoint
├── chunks/         content-addressed objects (file chunks AND snapshot tree nodes)
│   ├── 00/…  ff/   v2: fan-out by the first hash byte
│   │   └── 9a0c…e1 file name = remaining 62 hex chars of BLAKE3(content)
└── tmp/            in-flight chunk writes. Emptied on open.
```

### 2.1 HEADER

| offset | size | field |
|---|---|---|
| 0 | 8 | magic `OHSNAPFS` |
| 8 | 4 | format version (u32 LE): `1` = flat `chunks/<hex>`, `2` = fan-out `chunks/xx/<rest>` |
| 12 | 4 | state: `0` clean, `1` migrating |
| 16 | 4 | target version while migrating |
| 20 | 4 | crc32 of bytes 0..20 |

The header is written **last** by `init` (its presence means the store is fully initialised) and **last** by
`migrate` (the header flip is the migration's commit point). It is always replaced atomically.

### 2.2 Atomic file replacement

The header and the checkpoint are replaced like this:

1. write `.<name>.tmp`
2. `fsync(tmp)`
3. `rename(tmp, name)`
4. `fsync(directory)`

Step 4 is easy to forget. Without it, the rename itself may not be durable after a power cut on ext4 and
similar filesystems.

### 2.3 Chunk files

A chunk file's name is the hash of its content. Chunk files are immutable, which gives several properties:

* Readers never need a lock to read chunk data.
* Two writers producing the same chunk race harmlessly: both renames install identical bytes.
* Dedup is a single `exists()` check.
* Verification is `BLAKE3(bytes) == name`.

The write sequence is tmp file → fsync → rename into place → fsync the parent directory.

### 2.4 Checkpoint (`meta.ckpt`)

`"OHSNAPCK" | version u32 | crc32(body) u32 | len u64 | body`. The body is the whole `MetaState`:
`lsn`, `next_ino`, every inode, and every snapshot record. It uses the hand-written codec in `codec.rs`,
so the byte layout is explicit and stable rather than whatever a serialization library chooses.

## 3. Metadata model

`MetaState` holds `BTreeMap<Ino, Inode>`, `BTreeMap<String, Snapshot>`, `next_ino` and `lsn`.

* A **file** inode holds `size` and `Vec<ChunkRef { id, offset, len }>`. Storing `offset` lets a read at
  byte X find its chunk by binary search (`partition_point`) in O(log n), instead of scanning.
* A **directory** inode holds `parent` and `BTreeMap<name, Ino>`. The map is sorted, which makes `readdir`
  and the Merkle encoding deterministic.
* A **symlink** inode holds `target`.

### 3.1 Ops are deterministic

Every change is an `Op` (`Create`, `SetContent`, `SetAttr`, `Remove`, `Rename`, `SnapshotCreate`,
`SnapshotDelete`, `Restore`) that carries **everything** needed to apply it: the inode number to allocate,
the timestamp and the chunk list. `apply(state, op)` is a pure function of its inputs. That property is
what makes log replay correct.

### 3.2 Check, then mutate

`MetaState::check(op)` validates without mutating. The engine calls it **before** logging, so the log
never contains an op that would fail. `apply` calls `check` again and then mutates. A failed apply leaves
the state untouched, which `meta::tests::rmdir_non_empty_fails_and_state_unchanged` tests.

POSIX rules enforced in `check`:

| Rule | Error |
|---|---|
| rmdir of a non-empty directory | ENOTEMPTY |
| rename of a dir into itself or a descendant (walks parent pointers) | EINVAL |
| rename of a file over a dir | EISDIR |
| rename of a dir over a file | ENOTDIR |
| rename of a dir over a non-empty dir | ENOTEMPTY |
| rename over an existing file | allowed: atomic replace |
| rename onto itself | no-op |
| names `""`, `.`, `..`, containing `/` or NUL, or longer than 255 bytes | EINVAL |

## 4. The write-ahead log

### 4.1 Record format

```
| len u32 | crc32(len‖lsn‖payload) u32 | lsn u64 | payload = Op::encode() |
```

### 4.2 Commit protocol

```
1. data:  chunk → tmp → fsync → rename → fsync(dir)      (store.rs)
2. check: MetaState::check(op)                          (no side effects)
3. log:   append record, fdatasync          ◄── COMMIT POINT
4. apply: MetaState::apply(op), state.lsn = lsn
5. every 1000 ops: checkpoint (atomic replace), then truncate the WAL
```

### 4.3 Recovery

```
state = decode(meta.ckpt)                    # crc-checked
for record in wal.log:
    stop at the first short or crc-bad record or non-increasing lsn   # torn tail
    if record.lsn <= state.lsn: skip                              # already in the checkpoint
    apply(state, record.op)
truncate wal.log after the last good record
write a fresh checkpoint, truncate the WAL
```

**Why only the tail can be torn.** Every append is fsynced before the next one starts. A torn record can
therefore only be the last one, and stopping there loses only that one uncommitted op.

**Why the "skip lsn ≤ checkpoint" rule matters.** We may crash after writing a new checkpoint but before
truncating the WAL. On reopen the WAL still holds ops that are already inside the checkpoint. Skipping
them by LSN makes recovery idempotent. This exact crash is the `checkpoint_before_wal_reset` test.

### 4.4 Crash points and expected outcomes

`fault.rs` defines named points. With `OHSNAP_CRASH_AT=<point>[:N]` the process calls `abort()` at the
Nth hit. `tests/crash.rs` overwrites a file and crashes at each point:

| Point | Where | After recovery the file is |
|---|---|---|
| `chunk_after_tmp_write` | chunk in tmp/, not renamed | **old** (tmp cleaned on open) |
| `chunk_after_rename` | chunk stored, op not logged | **old** (chunk is an orphan; `gc` reclaims it) |
| `wal_before_append` | about to log | **old** |
| `wal_torn_write` | half a record written and fsynced | **old** (torn tail detected and truncated) |
| `wal_after_append` | logged, not applied in memory | **new** (replayed) |
| `apply_after` | logged and applied | **new** |
| `checkpoint_after_tmp` | new checkpoint in tmp | **new** (old checkpoint + WAL) |
| `checkpoint_after_rename` | new checkpoint live, WAL not reset | **new** (WAL ops skipped by LSN) |
| `checkpoint_before_wal_reset` | same, explicitly | **new** |
| `migrate_mid` | halfway through moving chunks | store refuses to open until `migrate` resumes or rolls back |

Separately, `random_kill9_torture` sends SIGKILL at varied times over 8 rounds. It checks that every
write reported as `COMMITTED` survives, and that `fsck` and `scrub` stay clean.

## 5. Content-defined chunking

The chunker is FastCDC-style (`chunker.rs`): the gear hash `h = (h << 1) + GEAR[byte]` uses a 256-entry
table generated at compile time with SplitMix64, so it is deterministic everywhere. A cut happens where
the **top** bits of `h` are zero. The top bits depend on the last ~64 bytes, which makes this a rolling
window for the cost of one shift and one add per byte.

* Sizes: min 2 KiB, avg 8 KiB, max 64 KiB.
* **Skip the first `min` bytes** of each chunk, warming the hash with 64 bytes before `min`. No cut is
  allowed there, and not hashing those bytes is a large part of FastCDC's speed.
* **Normalised chunking.** Between min and avg the mask is harder (2 more bits). After avg it is easier
  (2 fewer bits). This tightens the size distribution around avg.

The design was checked by measurement, not by assuming. For a 1-byte insert into 4 MiB of random data,
an average of **1.04** chunks change, with a rare worst case of 7 (`examples/cdc_resync.rs`). The tail
comes from the min-skip. After an edit, an old cut point can fall inside the new chunk's skipped region,
so the cut sequence takes a chunk or two to fall back in step. Fixed-size blocks would change **every**
block after the insert.

## 6. Snapshots (Merkle trees)

A snapshot writes the live tree into the chunk store as **tree nodes**:

```
File node: v1 'F' mode uid gid mtime size [ (chunk_id, len) … ]
Dir node:  v1 'D' mode uid gid mtime [ (name, child_node_id) … ]   (sorted by name)
Symlink:   v1 'L' mode uid gid mtime target
node_id = BLAKE3(encoding)
```

The snapshot record is `{name, root_id, created, files, logical_bytes}`. It is logged as a WAL op, so
snapshot creation is crash-safe like everything else.

* **Cheap.** Unchanged subtrees encode identically, hash identically and are already stored. A second
  snapshot of an unchanged 64-file tree took 0.5 ms and wrote 0 new objects, which
  `snapshots_are_cheap_and_share_everything_unchanged` asserts. Changing one file writes at most 4 new
  objects: the chunk, the file node, the parent dir node and the root.
* **Fast diff.** Equal ids mean equal subtrees, so diff skips them without loading them.
* **Verifiable.** `snapshot verify` re-hashes every node and chunk from disk, bypassing the cache. Trusting
  one 32-byte root is enough to verify everything below it.
* **Restore** is the op `Restore { root }`. Apply rebuilds the inode table from the tree, assigning fresh
  inode numbers in depth-first order, which is deterministic and therefore replayable. The engine first
  verifies the whole snapshot and **refuses to restore a damaged one**.

## 7. Concurrency

`fuser` 0.19 dispatches requests on `n_threads` workers and calls handlers through `&self`. The engine is
`Send + Sync`.

```
files:   Mutex<HashMap<Ino, Arc<Mutex<OpenFile>>>>   (map lock held only to clone the Arc)
per-file Mutex<OpenFile>                             write buffer and dirty flag
gc_guard RwLock<()>                                  writers: read, gc/scrub: write
inner:   RwLock<Inner { state, wal }>                metadata
store:   lock-free (immutable files) + ShardedLru (16 mutexes)
```

* **Lock order** is always `files map → per-file → gc_guard → inner`, so the code has no deadlocks by
  construction.
* **Expensive work runs outside the global lock.** Chunking, hashing and chunk writes for file A and
  file B run in parallel, holding only their own per-file locks. `inner.write()` is held only for
  check + append + apply.
* **Readers** take `inner.read()` just long enough to binary-search and copy the needed `ChunkRef`s. They
  then fetch chunk data with no global lock. Because a read copies the chunk list under one lock, a read
  sees one version of the file, never a torn mix. `tests/stress.rs` verifies this with self-checking
  content.
* **The gc race.** A writer stores chunk C, and before it commits the op that references C, gc sees C as
  unreferenced and deletes it. `gc_guard` prevents this: writers hold it shared from the first `put` to
  the commit, and gc holds it exclusively. `gc_racing_with_writers_never_loses_data` runs gc in a tight
  loop against writers.
* **Cross-process.** `LOCK` is held with `flock` (`File::try_lock`). A second process, such as `gc` run
  while the store is mounted, gets a clear `Busy` error.

## 8. Caching

`cache.rs` is a hand-written LRU: a `HashMap<K, slot>` plus a doubly linked list stored in a `Vec` slab
with index links and a free list. It uses no `unsafe` and no `Rc<RefCell>`, and `get` and `insert` are
O(1). The budget is measured in **bytes**, because chunks vary in size. `ShardedLru` keeps 16 of these,
selected by the first hash byte, with atomic hit and miss counters.

Hits skip disk I/O **and** re-hashing. Data in the cache was verified when it was loaded, and the cache
lives in our own address space. The measured effect is 6.3 GiB/s warm vs. 1.2 GiB/s cold, and in
`ohsnap bench` the hit rate rises from 49.7% to 83.2% when the cache grows from 8 to 64 MiB.

## 9. Integrity

* **On read:** every cache miss re-hashes the chunk and compares it with its name. A mismatch returns
  `Corrupt`, which becomes EIO to the kernel and is logged by the mount. Bad bytes are never returned.
* **`scrub`:** re-hashes every object on disk. It cross-checks that every chunk referenced by live files
  or any snapshot exists, runs `fsck` on the metadata (dangling entries, double-linked inodes, parent
  pointers, size vs. chunk sum), and reports stray files and reclaimable garbage.
* **Decoders:** every length and count is bounds-checked against the remaining input, so corrupt metadata
  yields `Err`, not a panic or a giant allocation. This is proptested and fuzzed.

## 10. Format versioning and migration

See [MIGRATION.md](MIGRATION.md) for the runbook. Summary:

* v1 keeps all chunks in one directory. v2 fans out into 256 directories, the same trick Git uses for
  loose objects.
* The header is set to `Migrating{to}` first, then each chunk is moved with an atomic `rename`. Then
  **every referenced object is verified present in the new layout**, and only then does the header flip to
  `{to, Clean}`.
* A crash midway is safe. Normal open refuses the store with instructions. Re-running resumes, and
  `--to <old>` rolls back.
* A build refuses to open a store whose version is newer than it understands.

## 11. Trade-offs and alternatives considered

| Decision | Alternative | Why this choice (for now) |
|---|---|---|
| Whole-file write buffer per open file | Chunk-level copy-on-write with dirty ranges | Simple and obviously correct. Dedup makes re-chunking unchanged regions cheap in space (not in CPU). Roadmap item #1 |
| Logical (op) logging | Physical page logging | Ops are tiny, human-debuggable and replay deterministically. There are no pages to log |
| fsync per commit | Group commit | Correctness first. Group commit is a clear next step and easy to measure (roadmap) |
| BLAKE3 | SHA-256 | About 3–6x faster in software, parallelisable, and still cryptographically strong for content addressing |
| Hand-written binary codec | serde + bincode | The bytes *are* the file format. Explicit layout, no version drift from a dependency upgrade, easy to fuzz |
| Separate checkpoint + WAL | WAL only | A WAL alone grows forever and replay time grows with it. Checkpoints bound recovery time |
| One global metadata RwLock | Per-directory locks | Commits are short, and per-directory locking makes rename's two-parent case and deadlock avoidance much harder. Data I/O, the expensive part, is already parallel |
| Snapshots only while unmounted | Control file or socket in the mount | Keeps the lock model simple for v0.1. A `.ohsnap/` control directory is on the roadmap |
