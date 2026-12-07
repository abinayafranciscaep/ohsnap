# Contributing

We work like a small team: **issues → branches → reviewed PRs → green CI → merge**.

## Workflow

1. Pick or open an issue (see `docs/ROADMAP.md`). Assign yourself.
2. Create a branch: `git switch -c 12-group-commit`, starting with the issue number.
3. Make the change **with tests**. A bug fix starts with a failing test.
4. Before you push, run:
   ```bash
   cargo fmt --all && cargo clippy --all-targets -- -D warnings && cargo test
   ```
5. Open a PR with `Closes #12`. Fill in the template.
6. **At least one review from a teammate is required.** The author merges after approval and green CI
   (enable branch protection on `main`: Settings → Branches).

## Review checklist

* [ ] Does the change keep the WAL rule: **data durable → log → apply**?
* [ ] New on-disk bytes? Then you need a format version bump, a migration and tests (see `docs/MIGRATION.md`).
* [ ] New lock? Does it follow the lock order in `docs/DESIGN.md` §7?
* [ ] Can any decoder panic on bad input? Add the case to `fuzz/` or the proptests.
* [ ] Are performance claims backed by `cargo bench` / `ohsnap bench` output in the PR description?
* [ ] Docs updated (DESIGN, README numbers, AI_USE_LOG if AI helped)?

## Commit messages

`area: imperative summary`, e.g. `wal: truncate torn tail before first append`.
