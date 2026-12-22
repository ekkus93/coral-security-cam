#!/usr/bin/env bash
# Cross-compile a benchmark here and run it on the board from a temporary
# directory (removed afterwards). Nothing is installed on the board.
#   bench-on-board.sh              capture + detection + JPEG; fetches a test frame to captures/
#   bench-on-board.sh bench_h264 [alone|together]   H.264 encoding; saves no images
# Needs build/out/libtensorflowlite_c.so (scripts/build-tflite-c.sh).
# shellcheck disable=SC2029 # expanded here on purpose; every value is checked first
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
BIN="${1:-bench}"
arg="${2:-}"
[[ "$BIN" =~ ^[a-z0-9_]+$ && "$arg" =~ ^[a-z]*$ ]] || { echo "usage: bench-on-board.sh [bench | bench_h264 [alone|together]]" >&2; exit 1; }
BOARD="${BOARD:-mendel@192.168.100.2}"
SSH=(-o BatchMode=yes -o ConnectTimeout=8)
LIB=build/out/libtensorflowlite_c.so
[ -f "$LIB" ] || { echo "$LIB missing: run scripts/build-tflite-c.sh" >&2; exit 1; }
CARGO_TARGET_DIR=target/cross cargo build -q --release --target aarch64-unknown-linux-gnu --bin "$BIN"
dir="$(ssh "${SSH[@]}" "$BOARD" 'mktemp -d /tmp/coral-bench.XXXXXX')"
[[ "$dir" =~ ^/tmp/coral-bench\.[A-Za-z0-9]+$ ]] || { echo "unexpected directory: $dir" >&2; exit 1; }
trap 'ssh "${SSH[@]}" "$BOARD" "rm -r $dir"' EXIT
scp -q "${SSH[@]}" target/cross/aarch64-unknown-linux-gnu/release/"$BIN" "$LIB" "$BOARD:$dir/"
[ "$BIN" != bench ] || arg="$dir/rust-720p.jpg"
ssh "${SSH[@]}" "$BOARD" "timeout 80 $dir/$BIN $dir/libtensorflowlite_c.so $arg"
[ "$BIN" = bench ] || exit 0
mkdir -p captures
scp -q "${SSH[@]}" "$BOARD:$dir/rust-720p.jpg" captures/
