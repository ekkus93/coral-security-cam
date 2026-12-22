#!/usr/bin/env bash
# Build everything here and try the camera app on the board from a temporary
# directory. Nothing is installed; the app, its recordings and settings are
# removed when it ends.
#   [LOGIN=admin] PASSWORD=... run-on-board.sh [seconds]     then open https://192.168.100.2:8443
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
SECONDS_TO_RUN="${1:-600}"
[[ "$SECONDS_TO_RUN" =~ ^[0-9]+$ ]] || { echo "seconds must be a number" >&2; exit 1; }
: "${PASSWORD:?set PASSWORD to the login password (at least 10 characters)}"
BOARD="${BOARD:-mendel@192.168.100.2}"
LISTEN="${LISTEN:-192.168.100.2:8443}"
SSH=(-o BatchMode=yes -o ConnectTimeout=8)
LIB=build/out/libtensorflowlite_c.so
MODEL=build/models/ssd_mobilenet_v2_coco_quant_postprocess_edgetpu.tflite
for f in "$LIB" "$MODEL"; do [ -f "$f" ] || { echo "$f missing" >&2; exit 1; }; done
[ -d web/node_modules ] || (cd web && npm ci)
(cd web && npm run build)
CARGO_TARGET_DIR=target/cross cargo build -q --release --target aarch64-unknown-linux-gnu --bin coral-security-cam
dir="$(ssh "${SSH[@]}" "$BOARD" 'mktemp -d /tmp/coral-app.XXXXXX')"
case "$dir" in /tmp/coral-app.*) ;; *) echo "unexpected directory: $dir" >&2; exit 1 ;; esac
# also after Ctrl-C: let the app close the camera before its files go away
cleanup() {
  ssh "${SSH[@]}" "$BOARD" "pkill -TERM -f '$dir/[c]oral-security-cam run'
    for i in \$(seq 40); do pgrep -f '$dir/[c]oral-security-cam run' >/dev/null || break; sleep 0.5; done; rm -r $dir"
}
trap cleanup EXIT
scp -q "${SSH[@]}" target/cross/aarch64-unknown-linux-gnu/release/coral-security-cam "$LIB" "$MODEL" "$BOARD:$dir/"
printf '%s\n' "$PASSWORD" | ssh "${SSH[@]}" "$BOARD" "$dir/coral-security-cam set-password --data $dir/data --user ${LOGIN:-admin}"
echo "running for $SECONDS_TO_RUN s in $dir"
ssh "${SSH[@]}" "$BOARD" "timeout -s INT $SECONDS_TO_RUN $dir/coral-security-cam run --data $dir/data \
  --tflite $dir/libtensorflowlite_c.so --model $dir/$(basename "$MODEL") --listen $LISTEN" || [ $? -eq 124 ]
