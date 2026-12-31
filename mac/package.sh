#!/bin/bash
# Build, test, sign and package Nova on a Mac.
#
#   mac/package.sh [options]
#
#   --arch LIST        arm64, x86_64 or universal (default: universal)
#   --identity NAME    "Developer ID Application: …" to sign with (default: ad hoc, for this Mac only)
#   --notary PROFILE   credentials saved with "xcrun notarytool store-credentials" (needs --identity)
#   --notary-api       use NOTARY_KEY_FILE, NOTARY_KEY_ID and NOTARY_ISSUER_ID (needs --identity)
#   --out FOLDER       where the results go (default: target/mac)
#   --no-tests         skip the tests
#   --bin FOLDER       use FOLDER/arm64 and FOLDER/x86_64 with nova-desktop and nova instead of building
#
# It needs Xcode's command line tools and rustup. Sourcing this file only defines the functions.
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
BUNDLE_ID=net.tensorworks.nova
export MACOSX_DEPLOYMENT_TARGET=13.0

version() { sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml"; }

# Rust's name for an architecture.
target() { case $1 in arm64) echo aarch64-apple-darwin ;; x86_64) echo x86_64-apple-darwin ;; *) echo "Unknown architecture: $1" >&2; return 1 ;; esac; }

# run_tests ARCH...: an Intel build runs through Rosetta on Apple silicon.
run_tests() {
  local arch
  for arch in "$@"; do
    if ! arch "-$arch" /usr/bin/true 2>/dev/null; then
      echo "Skipping the $arch tests, which this Mac cannot run." >&2
      continue
    fi
    rustup target add "$(target "$arch")"
    (cd "$ROOT" && cargo test --locked -p tensorworks-nova -p tensorworks-nova-cli -p nova --target "$(target "$arch")")
    # Whether a preview can get out of its web view. This opens a window, and needs macOS 14.
    if [ "$(sw_vers -productVersion | cut -d. -f1)" -ge 14 ]; then
      (cd "$ROOT" && cargo test --locked -p nova --target "$(target "$arch")" -- --ignored --nocapture pages_are_locked_in)
    fi
  done
}

# build FOLDER ARCH...: programs for each architecture, in FOLDER/ARCH.
build() {
  local out=$1 arch program
  shift
  for arch in "$@"; do
    rustup target add "$(target "$arch")"
    (cd "$ROOT" && cargo build --release --locked -p nova -p tensorworks-nova-cli --target "$(target "$arch")")
    mkdir -p "$out/$arch"
    for program in nova-desktop nova; do
      cp "$ROOT/target/$(target "$arch")/release/$program" "$out/$arch/"
    done
  done
}

# join FOLDER OUT ARCH...: one program for all architectures.
join() {
  local from=$1 out=$2 program arch
  shift 2
  mkdir -p "$out"
  for program in nova-desktop nova; do
    local parts=()
    for arch in "$@"; do parts+=("$from/$arch/$program"); done
    lipo -create "${parts[@]}" -output "$out/$program"
    chmod 755 "$out/$program"
  done
}

info_plist() {
  cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>CFBundleExecutable</key><string>nova</string>
  <key>CFBundleIconFile</key><string>Nova</string>
  <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleName</key><string>Nova</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$(version)</string>
  <key>CFBundleVersion</key><string>$(version)</string>
  <key>CFBundleURLTypes</key>
  <array>
    <dict>
      <key>CFBundleURLName</key><string>$BUNDLE_ID.link</string>
      <key>CFBundleURLSchemes</key><array><string>nova</string></array>
    </dict>
    <dict>
      <key>CFBundleURLName</key><string>$BUNDLE_ID.magnet</string>
      <key>CFBundleURLSchemes</key><array><string>magnet</string></array>
    </dict>
  </array>
  <key>CFBundleDocumentTypes</key>
  <array>
    <dict>
      <key>CFBundleTypeName</key><string>Torrent</string>
      <key>CFBundleTypeRole</key><string>Viewer</string>
      <key>LSHandlerRank</key><string>Alternate</string>
      <key>LSItemContentTypes</key><array><string>org.bittorrent.torrent</string></array>
    </dict>
  </array>
  <key>UTImportedTypeDeclarations</key>
  <array>
    <dict>
      <key>UTTypeIdentifier</key><string>org.bittorrent.torrent</string>
      <key>UTTypeDescription</key><string>Torrent</string>
      <key>UTTypeConformsTo</key><array><string>public.data</string></array>
      <key>UTTypeTagSpecification</key>
      <dict>
        <key>public.filename-extension</key><array><string>torrent</string></array>
        <key>public.mime-type</key><array><string>application/x-bittorrent</string></array>
      </dict>
    </dict>
  </array>
  <key>NSAppTransportSecurity</key>
  <dict><key>NSAllowsLocalNetworking</key><true/></dict>
  <key>NSCameraUsageDescription</key>
  <string>A preview can use the camera after you allow it in the menu of the preview.</string>
  <key>NSMicrophoneUsageDescription</key>
  <string>A preview can use the microphone after you allow it in the menu of the preview.</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.utilities</string>
  <key>LSMinimumSystemVersion</key><string>$MACOSX_DEPLOYMENT_TARGET</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSLocalNetworkUsageDescription</key>
  <string>Nova finds peers on your local network and shares files with them.</string>
  <key>NSPrincipalClass</key><string>NSApplication</string>
</dict>
</plist>
EOF
}

# bundle PROGRAM APP
bundle() {
  local program=$1 app=$2
  rm -rf "$app"
  mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
  cp "$program" "$app/Contents/MacOS/nova"
  cp "$ROOT/mac/Nova.icns" "$app/Contents/Resources/"
  info_plist >"$app/Contents/Info.plist"
  if command -v plutil >/dev/null; then plutil -lint -s "$app/Contents/Info.plist"; fi
}

# What the hardened runtime lets the app use. Previews ask for these.
entitlements() {
  cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>com.apple.security.device.audio-input</key><true/>
  <key>com.apple.security.device.camera</key><true/>
</dict>
</plist>
EOF
}

# sign IDENTITY PATH...: "-" signs ad hoc, without a time stamp or the hardened runtime.
sign() {
  local identity=$1 path options=() rights own
  shift
  rights=$(mktemp)
  entitlements >"$rights"
  [ "$identity" = - ] || options=(--options runtime --timestamp)
  for path in "$@"; do
    own=(${options[@]+"${options[@]}"})
    case $path in *.app) own+=(--entitlements "$rights") ;; esac
    codesign --force --sign "$identity" ${own[@]+"${own[@]}"} --identifier "$(sign_id "$path")" "$path"
    codesign --verify --strict --verbose=2 "$path"
  done
  rm "$rights"
}

sign_id() { case $1 in */nova) echo "$BUNDLE_ID.cli" ;; *) echo "$BUNDLE_ID" ;; esac; }

# image APP CLI DMG
image() {
  local app=$1 cli=$2 dmg=$3 folder size try
  folder=$(mktemp -d)
  cp -R "$app" "$cli" "$ROOT/LICENSE" "$folder/"
  ln -s /Applications "$folder/Applications"
  # Automatic sizing can exhaust the mounted volume while copying a universal binary.
  # Empty space compresses away in the read-only image.
  size=$(du -sm "$folder" | cut -f1)
  # The system can still hold the volume for a moment, which fails with "Resource busy".
  for try in 1 2 3 4 5; do
    if hdiutil create -volname Nova -fs HFS+ -size "$((size + 128))m" -srcfolder "$folder" -format UDZO -ov "$dmg"; then break; fi
    if [ $try = 5 ]; then return 1; fi
    sleep $((try * 5))
  done
  rm -rf "$folder"
}

# notarize PROFILE DMG
notarize() {
  local credentials=(--keychain-profile "$1") result
  if [ "$1" = --notary-api ]; then
    credentials=(--key "${NOTARY_KEY_FILE:?}" --key-id "${NOTARY_KEY_ID:?}" --issuer "${NOTARY_ISSUER_ID:?}")
  fi
  result=$(xcrun notarytool submit "$2" "${credentials[@]}" --wait --output-format json)
  printf '%s\n' "$result"
  if [ "$(printf '%s' "$result" | plutil -extract status raw -o - -)" != Accepted ]; then
    echo "Apple did not accept the disk image." >&2
    return 1
  fi
  xcrun stapler staple "$2"
  xcrun stapler validate "$2"
  codesign --verify --strict --verbose=2 "$2"
  spctl --assess --type open --context context:primary-signature --verbose "$2"
}

main() {
  local archs="arm64 x86_64" name=universal identity=- notary="" out="$ROOT/target/mac" tests=1 bin=""
  while [ $# -gt 0 ]; do
    case $1 in
      --arch) name=$2; [ "$2" = universal ] || { target "$2" >/dev/null; archs=$2; }; shift 2 ;;
      --identity) identity=$2; shift 2 ;;
      --notary) notary=$2; shift 2 ;;
      --notary-api) notary=$1; shift ;;
      --out) out=$2; shift 2 ;;
      --bin) bin=$2; shift 2 ;;
      --no-tests) tests=0; shift ;;
      *) sed -n '2,/^set /p' "${BASH_SOURCE[0]}" | sed '$d;s/^# \{0,1\}//'; [ "$1" = --help ]; return ;;
    esac
  done
  if [ -n "$notary" ] && [ "$identity" = - ]; then echo "Notarization needs --identity." >&2; return 1; fi
  [ "$(uname)" = Darwin ] || { echo "This needs a Mac." >&2; return 1; }
  # shellcheck disable=SC2086
  if [ $tests = 1 ]; then run_tests $archs; fi
  mkdir -p "$out"
  # shellcheck disable=SC2086
  if [ -z "$bin" ]; then bin="$out/bin"; build "$bin" $archs; fi
  # shellcheck disable=SC2086
  join "$bin" "$out" $archs
  bundle "$out/nova-desktop" "$out/Nova.app"
  rm "$out/nova-desktop"
  sign "$identity" "$out/nova" "$out/Nova.app"
  local dmg
  dmg="$out/Nova-$(version)-$name.dmg"
  image "$out/Nova.app" "$out/nova" "$dmg"
  if [ "$identity" != - ]; then codesign --force --sign "$identity" --timestamp "$dmg"; fi
  if [ -n "$notary" ]; then notarize "$notary" "$dmg"; fi
  echo "$dmg"
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then main "$@"; fi
