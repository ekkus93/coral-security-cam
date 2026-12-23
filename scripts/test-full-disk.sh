#!/usr/bin/env bash
# Tests what the camera does when its disk is completely full. Doesn't need root.
set -euo pipefail
cd -P "$(dirname "${BASH_SOURCE[0]}")/.."
cargo test --locked --lib --no-run
# The test fills a small disk in memory that it makes for itself (see
# src/small_disk.rs), which it may do only in a namespace like this one.
namespace=(unshare --map-root-user --mount --propagation private)
"${namespace[@]}" true || { echo "this needs unshare and unprivileged user namespaces" >&2; exit 1; }
# no file can grow much beyond the size of that disk, wherever it is
ulimit -f 8192
out=$("${namespace[@]}" cargo test --locked --lib -- --ignored --exact pipeline::tests::works_on_a_full_disk) || { echo "$out"; exit 1; }
echo "$out"
# cargo succeeds too if no test has that name
grep -q '^test result: ok\. 1 passed;' <<< "$out" || { echo "the full-disk test didn't run" >&2; exit 1; }
