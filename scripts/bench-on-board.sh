#!/usr/bin/env bash
# Cross-compile a benchmark here and run it on the board from a temporary
# directory (removed afterwards). Nothing is installed on the board.
#   bench-on-board.sh              capture + detection + JPEG; fetches a test frame to captures/
#   bench-on-board.sh bench_h264 [alone|together]   H.264 encoding; saves no images
# Needs build/out/libtensorflowlite_c.so (scripts/build-tflite-c.sh).
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
BIN="${1:-bench}"
BOARD="${BOARD:-mendel@192.168.100.2}"
SSH=(-o BatchMode=yes -o ConnectTimeout=8)
LIB=build/out/libtensorflowlite_c.so
[ -f "$LIB" ] || { echo "$LIB missing: run scripts/build-tflite-c.sh" >&2; exit 1; }
CARGO_TARGET_DIR=target/cross cargo build -q --release --target aarch64-unknown-linux-gnu --bin "$BIN"
dir="$(ssh "${SSH[@]}" "$BOARD" 'mktemp -d /tmp/coral-bench.XXXXXX')"
case "$dir" in /tmp/coral-bench.*) ;; *) echo "unexpected directory: $dir" >&2; exit 1 ;; esac
trap 'ssh "${SSH[@]}" "$BOARD" "rm -r $dir"' EXIT
scp -q "${SSH[@]}" target/cross/aarch64-unknown-linux-gnu/release/$BIN "$LIB" "$BOARD:$dir/"
arg="${2:-}"; [ "$BIN" = bench ] && arg="$dir/rust-720p.jpg"
ssh "${SSH[@]}" "$BOARD" "timeout 80 $dir/$BIN $dir/libtensorflowlite_c.so $arg"
[ "$BIN" = bench ] || exit 0
mkdir -p captures
scp -q "${SSH[@]}" "$BOARD:$dir/rust-720p.jpg" captures/
