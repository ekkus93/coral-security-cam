#!/usr/bin/env bash
# Tests what the camera does when its disk is completely full, on a small file
# system in memory that only this script can see. Doesn't need root.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
cargo test --locked --lib --no-run
mkdir -p tmp/small-disk
# shellcheck disable=SC2016 # expanded by the inner shell
unshare --map-root-user --mount bash -c '
    mount -t tmpfs -o size=8m small tmp/small-disk
    SMALL_DISK="$PWD/tmp/small-disk" cargo test --locked --lib -- --ignored works_on_a_full_disk'
rmdir tmp/small-disk
