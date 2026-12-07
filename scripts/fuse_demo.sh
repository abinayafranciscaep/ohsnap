#!/usr/bin/env bash
# Mount OhSnap! as a real folder and use normal shell commands on it.
# Needs Linux with FUSE (`sudo apt install fuse3`), or the Docker image.
#   bash scripts/fuse_demo.sh
set -euo pipefail
cd "$(dirname "$0")/.."

if command -v ohsnap >/dev/null 2>&1; then OHSNAP=ohsnap; else
  cargo build --release --quiet
  OHSNAP=./target/release/ohsnap
fi
STORE=demo-store
MNT=demo-mnt
cleanup() {
fusermount3 -u "$MNT" 2>/dev/null || fusermount -u "$MNT" 2>/dev/null || umount "$MNT" 2>/dev/null || umount -l "$MNT" 2>/dev/null || true  
wait 2>/dev/null || true
  rm -rf "$STORE" "$MNT"
}
trap cleanup EXIT
rm -rf "$STORE" "$MNT"

$OHSNAP init "$STORE"
mkdir -p "$MNT"
$OHSNAP mount "$STORE" "$MNT" &
for _ in $(seq 50); do mountpoint -q "$MNT" && break; sleep 0.1; done
mountpoint -q "$MNT" || { echo "mount failed"; exit 1; }
echo "Mounted at $MNT:"; mount | grep "$MNT"

echo "== normal file operations"
mkdir -p "$MNT/projects/app"
echo "fn main() {}" > "$MNT/projects/app/main.rs"
head -c 5000000 /dev/urandom > "$MNT/projects/data.bin"
cp "$MNT/projects/data.bin" "$MNT/projects/data-copy.bin"
mv "$MNT/projects/app/main.rs" "$MNT/projects/app/lib.rs"
ls -la "$MNT/projects" "$MNT/projects/app"
cmp "$MNT/projects/data.bin" "$MNT/projects/data-copy.bin" && echo "copy is identical"

echo "== unmount, then look at it from the CLI"
fusermount3 -u "$MNT" 2>/dev/null || fusermount -u "$MNT" 2>/dev/null || umount "$MNT" 2>/dev/null || umount -l "$MNT"
wait
$OHSNAP stats "$STORE"
$OHSNAP scrub "$STORE"
