# AI use log

This is an honest record of where AI tools were used on this project, what they produced, and how the
output was checked. Keep adding to it. Reviewers care much more that the log is honest than that it is short.

## How to read this log

* **Generated**: the AI wrote it.
* **Verified by**: how we know it is right. A test name, a measurement or a manual check.
* **Human judgement**: what a person decided, changed or rejected.

## Entries

| Date | Tool | What | Generated | Verified by | Human judgement / changes |
|---|---|---|---|---|---|
| 2026-12-07 | Claude (Anthropic) | Initial implementation: all of `src/`, tests, benches, fuzz targets, CI, Dockerfile, docs | Yes, the whole v0.1 scaffold | 50 tests, clippy `-D warnings`, ~117M fuzz runs, real FUSE mount tests, benchmarks (all run before handing over) | Project idea, scope, requirements and name (OhSnap!) chosen by me. **TODO (me): read every module, then record here what I changed after review** |
| 2026-12-07 | Claude | CDC locality property initially asserted "≤4 chunks change after a 1-byte insert" | Yes | Proptest found a counter-example (6, then 9 changed chunks) | Measured the real distribution (`examples/cdc_resync.rs`: mean 1.04, rare tail ≤9) and replaced the guess with a loose per-case bound plus a strict average test. **Lesson: test claims, don't trust them** |
| 2026-12-07 | Claude | kill -9 torture test expected a new file to be either absent or complete | Yes | Test failed: a new file survived **empty** | Correct behaviour, not a bug: create and set-content are two ops, the same as `open(O_CREAT)` followed by a crash on ext4. The test was fixed and the reason documented |
| 2026-12-07 | Claude | Migration rollback of an *interrupted* upgrade | Yes | `interrupted_upgrade_can_resume_or_roll_back` failed ("no migration path v1→v1") | Fixed by treating `from == to` while migrating as an in-place rollback |
| | | | | | |

## Rules I follow

1. No AI-written code is merged without a test that would fail if it were wrong.
2. Numbers in the README come from running the code, never from the AI's estimate.
3. If I can't explain a piece of code in an interview, I don't claim it. I study it until I can, then
   note what I learned in `LEARNING_LOG.md`.
