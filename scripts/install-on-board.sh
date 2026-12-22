#!/usr/bin/env bash
# Build here, then install the camera on the board so that it starts at boot.
# Run it again to update; settings and recordings are kept. Asks for the
# board's sudo password.
#   install-on-board.sh [--uninstall]
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
[ $# -eq 0 ] || [ "$*" = --uninstall ] || { echo "usage: $0 [--uninstall]" >&2; exit 1; }
[ -t 0 ] || { echo "run this in a terminal: it asks for passwords" >&2; exit 1; }
BOARD="${BOARD:-mendel@192.168.100.2}"
SSH=(-o BatchMode=yes -o ConnectTimeout=8)
files=(board/*)
if [ $# -eq 0 ]; then
  LIB=build/out/libtensorflowlite_c.so
  MODEL=build/models/ssd_mobilenet_v2_coco_quant_postprocess_edgetpu.tflite
  for f in "$LIB" "$MODEL"; do [ -f "$f" ] || { echo "$f missing, see README.md" >&2; exit 1; }; done
  echo "Building..."
  [ -d web/node_modules ] || (cd web && npm ci)
  (cd web && npm run build >/dev/null)
  CARGO_TARGET_DIR=target/cross cargo build -q --release --target aarch64-unknown-linux-gnu --bin coral-security-cam
  files+=(target/cross/aarch64-unknown-linux-gnu/release/coral-security-cam "$LIB")
fi
dir="$(ssh "${SSH[@]}" "$BOARD" 'mktemp -d /tmp/coral-install.XXXXXX')"
case "$dir" in /tmp/coral-install.*) ;; *) echo "unexpected directory: $dir" >&2; exit 1 ;; esac
trap 'ssh "${SSH[@]}" "$BOARD" "rm -rf $dir"' EXIT
scp -q "${SSH[@]}" "${files[@]}" "$BOARD:$dir/"
[ $# -gt 0 ] || scp -q "${SSH[@]}" "$MODEL" "$BOARD:$dir/person.tflite"
echo "Installing on the board. sudo asks for mendel's password there."
ssh -t "${SSH[@]}" "$BOARD" "sudo bash $dir/install.sh $*"
