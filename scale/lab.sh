#!/usr/bin/env bash
# Run scenarios with real nodes, each in namespaces of its own that end with it: lab.sh [-j jobs] [scenario...]
# Needs root for the namespaces, and aria2 and faketime for some scenarios. Build nova-cli and nova-scale in release mode first.
set -eu
jobs=4
[ "${1:-}" = -j ] && jobs=$2 && shift 2
target=${CARGO_TARGET_DIR:-target}/release
SCALE=$(realpath "$target/nova-scale") CLI=$(realpath "$target/nova-cli")
export SCALE CLI
[ $# -gt 0 ] || set -- $("$SCALE" lab)
TMPDIR=$(mktemp -d)
export TMPDIR
trap 'rm -rf "$TMPDIR"' EXIT
trap 'exit 130' INT TERM
# The first process of a namespace gets no signals that it does not handle, and everything else ends with it.
# Faketime names its shared memory after process IDs, which repeat between namespaces.
first='trap "exit 130" INT TERM; mount -t tmpfs tmpfs /dev/shm; "$SCALE" lab --cli "$CLI" "$1" & wait $!'
printf '%s\n' "$@" |
    xargs -P "$jobs" -I{} unshare -nmpf --mount-proc --kill-child --propagation private sh -c "$first" sh {}
