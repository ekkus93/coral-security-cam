#!/usr/bin/env bash
# Tests what the camera does when its disk is completely full, on a small file
# system in memory that only this script can see. Doesn't need root.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
cargo test --locked --lib --no-run
mkdir -p tmp/small-disk
trap 'rmdir tmp/small-disk' EXIT
# The test fills whatever is there, so it must not start on the real disk.
# shellcheck disable=SC2016 # expanded by the inner shell
unshare --map-root-user --mount bash -euo pipefail -c '
    disk="$PWD/tmp/small-disk"
    mount -t tmpfs -o size=8m small "$disk"
    mountpoint -q "$disk" || { echo "$disk is not a separate disk" >&2; exit 1; }
    read -r type blocks size < <(stat -f -c "%T %b %S" "$disk")
    [ "$type" = tmpfs ] && [ $((blocks * size)) = $((8 << 20)) ] || { echo "$disk is not the small disk: $type, $blocks blocks of $size" >&2; exit 1; }
    SMALL_DISK="$disk" cargo test --locked --lib -- --ignored works_on_a_full_disk'
