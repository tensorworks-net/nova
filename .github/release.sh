#!/bin/bash
# release.sh IN OUT: turn the build artifacts in IN (windows-unsigned, macos-adhoc, linux) into the files of a release.
set -euo pipefail
in=$(cd "$1" && pwd)
mkdir -p "$2"
out=$(cd "$2" && pwd)
version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' "$(dirname "$0")/../Cargo.toml")
(cd "$in/windows-unsigned" && sha256sum --check --quiet SHA256SUMS)
(cd "$in/linux" && sha256sum --check --quiet SHA256SUMS)

cp "$in/windows-unsigned/Nova-$version-x64.msi" "$out/Nova-$version-windows-x64.msi"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/Nova-$version"
cp "$in"/windows-unsigned/{nova-desktop.exe,nova.exe,LICENSE} "$work/Nova-$version/"
rm -f "$out/Nova-$version-windows-x64.zip"
(cd "$work" && zip -q -r "$out/Nova-$version-windows-x64.zip" "Nova-$version")
cp "$in/macos-adhoc/Nova-$version-universal.dmg" "$out/Nova-$version-macos-universal.dmg"
cp "$in/linux/Nova-$version-linux-x64.deb" "$in/linux/Nova-$version-linux-x64.tar.gz" "$out/"
(cd "$out" && sha256sum Nova-"$version"-* >SHA256SUMS && cat SHA256SUMS)
