#!/bin/bash
# Import the protected environment's Apple credentials only on a disposable signing runner.
set -euo pipefail
[[ $(uname) = Darwin && ${RUNNER_ENVIRONMENT:-} = github-hosted ]] || exit 1
: "${DEVELOPER_ID_P12:?}" "${P12_PASSWORD:?}" "${NOTARY_P8:?}" "${NOTARY_KEY_ID:?}" "${NOTARY_ISSUER_ID:?}"
umask 077
work=$(mktemp -d "$RUNNER_TEMP/nova-signing.XXXXXXXX")
chain="$work/release.keychain-db"
cleanup() {
  security delete-keychain "$chain" 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT
export NOTARY_KEY_FILE="$work/AuthKey_$NOTARY_KEY_ID.p8"
printf '%s' "$DEVELOPER_ID_P12" | base64 -D > "$work/developer.p12"
printf '%s' "$NOTARY_P8" | base64 -D > "$NOTARY_KEY_FILE"
unset DEVELOPER_ID_P12 NOTARY_P8
password=$(openssl rand -hex 32)
security create-keychain -p "$password" "$chain"
security unlock-keychain -p "$password" "$chain"
security import "$work/developer.p12" -k "$chain" -P "$P12_PASSWORD" -T /usr/bin/codesign
unset P12_PASSWORD
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$password" "$chain" >/dev/null
security list-keychains -d user -s "$chain"
identity=$(security find-identity -v -p codesigning "$chain" | awk '/"Developer ID Application: / {print $2}')
[[ "$identity" =~ ^[0-9A-Fa-f]{40}$ ]] || { echo 'Expected one valid Developer ID Application identity.' >&2; exit 1; }
mac/package.sh --no-tests --bin "$PWD/target/slices" --identity "$identity" --notary-api
