#!/bin/bash
# Check the actual DMG payload, including the slices that cannot run on this Mac.
set -euo pipefail
[ "$#" = 1 ] || { echo "Expected one universal DMG." >&2; exit 1; }
work=$(mktemp -d)
mount="$work/disk"
cleanup() {
  if [ -d "$mount" ]; then hdiutil detach "$mount" || return 1; fi
  rm -rf "$work"
}
trap cleanup EXIT
hdiutil attach -nobrowse -readonly -mountpoint "$mount" "$1"
app="$mount/Nova.app"
cli="$mount/nova"
test -L "$mount/Applications"
test -s "$mount/LICENSE"
lipo "$app/Contents/MacOS/nova" -verify_arch arm64 x86_64
lipo "$cli" -verify_arch arm64 x86_64
codesign --verify --strict --all-architectures "$app"
codesign --verify --strict --all-architectures "$cli"
export NOVA_KEYSTORE=0 DBUS_SESSION_BUS_ADDRESS=unix:path=/dev/null NOVA_DATA_DIR="$work/profile"
"$cli" --version | grep -Ex "nova [0-9]+\.[0-9]+\.[0-9]+"
