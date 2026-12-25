#!/bin/bash
# Package Nova for x64 Linux as a .deb and as an archive that runs without installation.
#
#   linux/package.sh [--bin FOLDER] [--out FOLDER]
#
#   --bin FOLDER   where nova and nova-cli are (default: target/release)
#   --out FOLDER   where the results go (default: target/linux)
#
# Build on the oldest system to support, as Nova needs a C library at least as new as the one there.
# It needs dpkg-dev.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
ID=net.tensorworks.nova
NAME=tensorworks-nova
bin="$ROOT/target/release" out="$ROOT/target/linux"
while [ $# -gt 0 ]; do
  case $1 in
    --bin) bin=$(cd "$2" && pwd); shift 2 ;;
    --out) out=$2; shift 2 ;;
    *) sed -n '2,/^set /p' "$0" | sed '$d;s/^# \{0,1\}//'; [ "$1" = --help ]; exit ;;
  esac
done
version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml")
[ "$("$bin/nova-cli" --version)" = "nova-cli $version" ] || { echo "nova-cli is not version $version." >&2; exit 1; }
for program in nova nova-cli; do
  file -b "$bin/$program" | grep -q 'ELF 64-bit.*x86-64' || { echo "$program is not an x64 Linux program." >&2; exit 1; }
done
mkdir -p "$out"
out=$(cd "$out" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
umask 022

folder="$work/Nova-$version"
mkdir "$folder"
install -m 755 "$bin/nova" "$bin/nova-cli" "$folder"
install -m 644 "$ROOT/LICENSE" "$folder"
tar --owner=0 --group=0 --numeric-owner -C "$work" -czf "$out/Nova-$version-linux-x64.tar.gz" "Nova-$version"

# OpenStack has a "nova" command of its own, so only nova-cli goes in the path.
root="$work/root"
install -D -m 755 -t "$root/usr/lib/$NAME" "$bin/nova" "$bin/nova-cli"
mkdir -p "$root/usr/bin"
ln -s "../lib/$NAME/nova-cli" "$root/usr/bin/nova-cli"
install -D -m 644 "$ROOT/linux/$ID.desktop" "$root/usr/share/applications/$ID.desktop"
install -D -m 644 "$ROOT/crates/nova-desktop/icons/nova.svg" "$root/usr/share/icons/hicolor/scalable/apps/$ID.svg"
install -D -m 644 "$ROOT/LICENSE" "$root/usr/share/doc/$NAME/copyright"
mkdir -p "$work/debian" "$root/DEBIAN"
printf 'Source: %s\n\nPackage: %s\nArchitecture: amd64\n' "$NAME" "$NAME" >"$work/debian/control"
depends=$(cd "$work" && dpkg-shlibdeps -O "root/usr/lib/$NAME/nova" "root/usr/lib/$NAME/nova-cli" | sed -n 's/^shlibs:Depends=//p')
[ -n "$depends" ] || { echo "The needed libraries are unknown." >&2; exit 1; }
cat >"$root/DEBIAN/control" <<CONTROL
Package: $NAME
Version: $version
Architecture: amd64
Maintainer: Tensorworks <https://github.com/tensorworks-net/nova/issues>
Installed-Size: $(du -sk --exclude=DEBIAN "$root" | cut -f1)
Depends: $depends
Recommends: libwebkit2gtk-4.1-0, bubblewrap
Section: net
Priority: optional
Homepage: https://tensorworks.net/labs/nova
Description: Share, search and preserve files on a peer-to-peer network
 Each collection has a signed catalog that you can search before you download
 any files. Nova also opens torrents and magnet links. File previews need
 WebKitGTK 4.1.
CONTROL
dpkg-deb --root-owner-group -Zxz --build "$root" "$out/Nova-$version-linux-x64.deb" >/dev/null
(cd "$out" && sha256sum "Nova-$version-linux-x64.deb" "Nova-$version-linux-x64.tar.gz" >SHA256SUMS)
echo "Linux packages in $out"
