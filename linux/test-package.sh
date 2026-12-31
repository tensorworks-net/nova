#!/bin/bash
# Check the archive and install, start and remove the .deb. Use a system that you can throw away, such as a container,
# as root. The app needs xvfb-run to start here.
set -euo pipefail
out=$(cd "${1:-"$(dirname "$0")/../target/linux"}" && pwd)
[ "$(id -u)" = 0 ] && [ -e /.dockerenv -o -n "${GITHUB_ACTIONS:-}" ] || { echo "Run this as root in a container." >&2; exit 1; }
(cd "$out" && sha256sum --check SHA256SUMS)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export NOVA_KEYSTORE=0 DBUS_SESSION_BUS_ADDRESS=unix:path=/dev/null NOVA_DATA_DIR="$work/profile"

# starts PROGRAM: it opens a window and stays.
starts() {
  local code=0
  timeout 8 xvfb-run -a dbus-run-session -- "$1" >"$work/log" 2>&1 || code=$?
  [ $code = 124 ] || { cat "$work/log"; echo "$1 ended with $code." >&2; return 1; }
}

export DEBIAN_FRONTEND=noninteractive
apt-get install -y -q "$out"/Nova-*-linux-x64.deb >/dev/null
[ "$(command -v nova)" = /usr/bin/nova ]
nova --version | grep -Fx "nova $(dpkg-query -W -f '${Version}' tensorworks-nova)"
starts /usr/lib/tensorworks-nova/nova
desktop-file-validate /usr/share/applications/net.tensorworks.nova.desktop
mkdir "$work/archive"
tar -C "$work/archive" -xzf "$out"/Nova-*-linux-x64.tar.gz
"$work"/archive/Nova-*/nova --version
starts "$(echo "$work"/archive/Nova-*/nova-desktop)"
apt-get remove -y -q tensorworks-nova >/dev/null
for path in /usr/lib/tensorworks-nova /usr/bin/nova /usr/share/applications/net.tensorworks.nova.desktop; do
  if [ -e "$path" ]; then echo "$path is still there." >&2; exit 1; fi
done
echo "The Linux packages work."
