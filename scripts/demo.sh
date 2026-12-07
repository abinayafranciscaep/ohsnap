#!/usr/bin/env bash
# A 1-minute tour of OhSnap! that needs NO FUSE (works on any Linux/macOS/WSL).
#   bash scripts/demo.sh
set -euo pipefail
cd "$(dirname "$0")/.."

if command -v ohsnap >/dev/null 2>&1; then OHSNAP=ohsnap; else
  cargo build --release --quiet
  OHSNAP=./target/release/ohsnap
fi
STORE=demo-store
rm -rf "$STORE" && trap 'rm -rf "$STORE" /tmp/ohsnap-demo-*' EXIT

step() { printf '\n\033[1;36m== %s\033[0m\n' "$*"; }

step "1. Create a store"
$OHSNAP init "$STORE"

step "2. Put some files in (one of them twice)"
head -c 3000000 /dev/urandom > /tmp/ohsnap-demo-big
echo "Hello from OhSnap!" > /tmp/ohsnap-demo-hello
$OHSNAP put "$STORE" /docs/hello.txt /tmp/ohsnap-demo-hello
$OHSNAP put "$STORE" /data/big.bin  /tmp/ohsnap-demo-big
$OHSNAP put "$STORE" /data/copy.bin /tmp/ohsnap-demo-big
$OHSNAP ls "$STORE" /data

step "3. Dedup: the copy costs (almost) nothing"
$OHSNAP stats "$STORE"

step "4. Take a snapshot, then change things"
$OHSNAP snapshot create "$STORE" before
echo "Hello, edited!" | $OHSNAP put "$STORE" /docs/hello.txt -
$OHSNAP rm "$STORE" /data/copy.bin
$OHSNAP snapshot diff "$STORE" before HEAD

step "5. Read the OLD version straight out of the snapshot"
$OHSNAP cat "$STORE" /docs/hello.txt --snapshot before

step "6. Integrity: scrub re-hashes every chunk"
$OHSNAP scrub "$STORE"

step "7. Simulate bit rot: flip one byte in one chunk file"
victim=$(find "$STORE/chunks" -type f -size +1k -print -quit)
printf '\xff' | dd of="$victim" bs=1 seek=100 count=1 conv=notrunc status=none
$OHSNAP scrub "$STORE" || echo "(scrub exited non-zero: corruption detected, as it should)"

step "8. Time travel: restore the snapshot"
$OHSNAP snapshot restore "$STORE" before 2>&1 || echo "(restore refused because the snapshot's data is damaged: also correct!)"

step "Done. Next: try 'bash scripts/fuse_demo.sh' on Linux to mount it as a folder."
