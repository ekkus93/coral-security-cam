#!/usr/bin/env bash
# Cross-build TensorFlow Lite's C library for the board (Debian 13, arm64).
# The version must match the TF tree the board's libedgetpu was built from
# (coral-dev-board-mini: scripts/build-libedgetpu.sh); a mismatch can segfault.
# Output: build/out/libtensorflowlite_c.so
set -euo pipefail
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TF_COMMIT=f4247ebb6f9e7421f38c3f01a9a5d5cd54bd24fd   # tag v2.19.1
IMAGE=coral-tflite-cross:trixie
JOBS="${JOBS:-8}"
B="$REPO/build" TF="$REPO/build/src/tensorflow"
mkdir -p "$B/src" "$B/tflite" "$B/out" "$B/logs"

fetch() {
  if [ "$(git -C "$TF" rev-parse HEAD 2>/dev/null || true)" != "$TF_COMMIT" ]; then
    [ -d "$TF/.git" ] || git init -q "$TF"
    git -C "$TF" fetch -q --depth 1 https://github.com/tensorflow/tensorflow.git "$TF_COMMIT"
    git -C "$TF" -c advice.detachedHead=false checkout -q FETCH_HEAD
  fi
  [ "$(git -C "$TF" rev-parse HEAD)" = "$TF_COMMIT" ]
}
# the two downloads are independent
fetch & f=$!
docker build -q -t "$IMAGE" "$REPO/docker/tflite-cross" >/dev/null & d=$!
wait "$f"; wait "$d"
[ "${1:-}" = --fetch-only ] && exit 0

docker run --rm -u "$(id -u):$(id -g)" -e HOME=/tmp -e JOBS="$JOBS" \
  -v "$TF:/src/tf:ro" -v "$B/tflite:/build" -v "$B/out:/out" "$IMAGE" bash -euo pipefail -c '
L=/src/tf/tensorflow/lite
cmake -G Ninja -S $L/tools/cmake/native_tools/flatbuffers -B /build/host-tools
cmake --build /build/host-tools -j"$JOBS"
FLATC=$(find /build/host-tools -type f -name flatc -perm -u+x | head -1); [ -n "$FLATC" ]
F="-funsafe-math-optimizations"
# GCC 14: XNNPACK fp16 kernels pass uint16_t* where float16_t* is expected
cmake -G Ninja -S $L/c -B /build/c -DCMAKE_BUILD_TYPE=Release \
  -DCMAKE_SYSTEM_NAME=Linux -DCMAKE_SYSTEM_PROCESSOR=aarch64 \
  -DCMAKE_C_COMPILER=aarch64-linux-gnu-gcc -DCMAKE_CXX_COMPILER=aarch64-linux-gnu-g++ \
  -DXNNPACK_ENABLE_ARM_I8MM=OFF -DTFLITE_HOST_TOOLS_DIR="$(dirname "$FLATC")" \
  -DCMAKE_C_FLAGS="$F -Wno-error=incompatible-pointer-types" -DCMAKE_CXX_FLAGS="$F"
cmake --build /build/c -j"$JOBS" -t tensorflowlite_c
SO=$(find /build/c -name libtensorflowlite_c.so | head -1); [ -n "$SO" ]
aarch64-linux-gnu-strip -o /out/libtensorflowlite_c.so "$SO"
aarch64-linux-gnu-readelf -d /out/libtensorflowlite_c.so | grep -E "NEEDED|SONAME"
'
# every C function src/detect.rs looks up must be exported (names may carry a version suffix)
docker run --rm -v "$B/out:/out:ro" "$IMAGE" aarch64-linux-gnu-nm -D --defined-only /out/libtensorflowlite_c.so \
  | awk '{sub(/@.*/, "", $3); print $3}' | sort -u > "$B/logs/exports.txt"
missing=0
for f in $(grep -oE '"TfLite[A-Za-z]+"' "$REPO/src/detect.rs" | tr -d '"' | sort -u); do
  grep -qx "$f" "$B/logs/exports.txt" || { echo "missing export: $f" >&2; missing=1; }
done
exit $missing
