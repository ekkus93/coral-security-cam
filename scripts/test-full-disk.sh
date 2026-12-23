#!/usr/bin/env bash
# Tests what the camera does when its disk is completely full, on a small file
# system in memory that only this script can see. Doesn't need root.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
cargo test --locked --lib --no-run
mkdir -p tmp
# a new one each time, so that nothing else can be there
disk=$(mktemp -d "$PWD/tmp/small-disk.XXXXXX")
trap 'rmdir "$disk"' EXIT
# The test fills whatever is there, so it must not start on the real disk. It
# checks all this once more, and then only uses the directory that it checked.
# shellcheck disable=SC2016 # expanded by the inner shell
unshare --map-root-user --mount --propagation private bash -euo pipefail -c '
    disk="$1"
    refuse() { echo "$disk is not the small disk: $1" >&2; exit 1; }
    mount -t tmpfs -o size=8m small "$disk"
    [ -d "$disk" ] && [ ! -L "$disk" ] || refuse "a link"
    mountpoint -q "$disk" || refuse "nothing is mounted there"
    [ "$(findmnt -nr -o FSTYPE,FSROOT,PROPAGATION -M "$disk")" = "tmpfs / private" ] || refuse "$(findmnt -nr -M "$disk")"
    read -r type blocks size < <(stat -f -c "%T %b %S" "$disk")
    [ "$type" = tmpfs ] && [ $((blocks * size)) = $((8 << 20)) ] || refuse "$type, $blocks blocks of $size"
    [ -z "$(ls -A "$disk")" ] || refuse "not empty"
    # no file can grow beyond the size of the disk, wherever it is
    ulimit -f 8192
    SMALL_DISK="$disk" cargo test --locked --lib -- --ignored works_on_a_full_disk' _ "$disk"
