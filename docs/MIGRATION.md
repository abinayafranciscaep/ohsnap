# Migration runbook: format v1 → v2 (and rollback)

This is the "safe change to production data" procedure. Treat a store like a production database: take a
backup, rehearse on a copy, verify, and know how to get back.

## What changes

| | v1 | v2 |
|---|---|---|
| Chunk path | `chunks/<64 hex>` | `chunks/<2 hex>/<62 hex>` |
| Why | simple | one huge directory gets slow (lookups, `ls`, backup tools) once there are millions of chunks |
| Metadata, WAL, checkpoint | unchanged | unchanged |

## Before you start

1. **Unmount** the store. `migrate` takes the store lock and will refuse if the store is in use.
2. **Scrub:** `ohsnap scrub STORE` must say `OK`. Never migrate a store with known corruption.
3. **Backup:** `cp -a STORE STORE.bak-$(date +%F)`. If you use btrfs or ZFS, a filesystem snapshot also works.
4. **Rehearse on the copy:** `ohsnap migrate STORE.bak-… --to 2 --verify`, then `scrub` it.
5. Note the snapshot roots: `ohsnap snapshot list STORE > roots-before.txt`.

## Run

```bash
ohsnap migrate STORE --to 2 --verify    # --verify re-hashes each chunk as it is moved
ohsnap info STORE                       # format version: v2, state: clean
ohsnap scrub STORE                      # OK
ohsnap snapshot list STORE | diff - roots-before.txt   # roots must be identical
```

Snapshot roots are content hashes of the metadata, not of paths on disk, so they **must not change**.
If they do, stop and roll back.

## What happens inside (and why each step is safe)

| Step | Crash here means | What to do |
|---|---|---|
| 1. Header → `{v1, Migrating{to: 2}}` (atomic) | Store marked as migrating. Nothing moved yet | Re-run `migrate --to 2`, or roll back with `--to 1` |
| 2. Move chunks one by one (`rename` is atomic per file) | Some chunks are in v1 paths, some in v2. None are lost or duplicated | Re-run: moved chunks are skipped because they are no longer in the old path |
| 3. Verify every chunk referenced by live files and all snapshots exists in v2 | Nothing changed yet | Re-run |
| 4. Header → `{v2, Clean}` (atomic) | **This is the commit point** | |

While the header says `Migrating`, a normal `open` refuses the store with:

```
an upgrade from v1 to v2 was interrupted; run `ohsnap migrate STORE --to 2` to finish it
```

This is deliberate. A v1 reader might otherwise look for chunks that have already moved.

## Rollback

* **During or after an interrupted upgrade:** `ohsnap migrate STORE --to 1` moves everything back and
  flips the header to v1.
* **After a completed upgrade:** the same command works. The same protocol runs in reverse.
* **Worst case:** restore the backup from "Before you start", step 3.

Every path is covered by tests:

| Scenario | Test |
|---|---|
| Upgrade, verify, roll back, verify | `tests/migration.rs::upgrade_v1_to_v2_then_roll_back` |
| Interrupted upgrade → roll back; interrupted again → resume | `tests/migration.rs::interrupted_upgrade_can_resume_or_roll_back` |
| Real process `abort()` at the 20th chunk move, then resume | `tests/crash.rs::crash_during_migration_is_resumable` |
| `--verify` refuses to carry a corrupt chunk forward, and the header stays v1 | `tests/migration.rs::migration_with_verify_refuses_to_carry_corruption` |
| A newer-format store is refused by an older build | `tests/migration.rs::newer_format_is_refused` |

## Lessons (for the design review)

* Make the commit point a **single atomic action**. Here that action is the header rename.
* Make every other step **idempotent**, so "just run it again" is always a correct answer.
* **Verify before you commit, not after.**
* Make the half-done state **loud**: refuse to open rather than guess.
