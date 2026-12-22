#!/usr/bin/env bash
# Take test photos with the board's camera and copy them to captures/<name>/
# (ignored by Git). Usage: photos-on-board.sh <name> [count] [seconds between]
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
name="${1:?usage: photos-on-board.sh <name> [count] [seconds]}" count="${2:-20}" gap="${3:-2}"
BOARD="${BOARD:-mendel@192.168.100.2}"
SSH=(-o BatchMode=yes -o ConnectTimeout=8)
out="captures/$name"
[ ! -e "$out" ] || { echo "$out already exists" >&2; exit 1; }
CARGO_TARGET_DIR=target/cross cargo build -q --release --target aarch64-unknown-linux-gnu --bin photos
dir="$(ssh "${SSH[@]}" "$BOARD" 'mktemp -d /tmp/coral-photos.XXXXXX')"
case "$dir" in /tmp/coral-photos.*) ;; *) echo "unexpected directory: $dir" >&2; exit 1 ;; esac
trap 'ssh "${SSH[@]}" "$BOARD" "rm -r $dir"' EXIT
scp -q "${SSH[@]}" target/cross/aarch64-unknown-linux-gnu/release/photos build/out/libtensorflowlite_c.so "$BOARD:$dir/"
ssh "${SSH[@]}" "$BOARD" "mkdir $dir/out && $dir/photos $dir/libtensorflowlite_c.so $dir/out $count $gap"
mkdir -p "$out"
scp -q "${SSH[@]}" "$BOARD:$dir/out/*.jpg" "$out/"
