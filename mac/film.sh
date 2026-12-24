#!/bin/bash
# Record Nova's window on a Mac while the keyboard walks through its pages.
#
#   mac/film.sh [options]
#
#   --app FILE         the application (default: target/mac/Nova.app)
#   --cli FILE         the command line client that makes the demo files (default: target/mac/nova-cli)
#   --out FILE         the video (default: target/mac/nova.mov)
#   --profile FOLDER   an existing profile to show (default: a new one with demo files, offline)
#   --size WxH         size of the window (default: 1280x760)
#
# The terminal needs Screen Recording and Accessibility under System Settings > Privacy & Security. Sourcing this file
# only defines the functions.
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
SHORTCUT_PAUSE=${SHORTCUT_PAUSE:-2}

# demo CLI PROFILE FILES: an index with a folder and a few files.
demo() {
  local cli=$1 profile=$2 files=$3 id n
  mkdir -p "$files/Field recordings"
  for n in 1 2 3 4 5 6; do
    head -c $((n * 700000)) /dev/urandom >"$files/Field recordings/Take $n.wav"
    head -c $((n * 90000)) /dev/urandom >"$files/Scan $n.pdf"
  done
  for n in $(seq 40); do echo "Take $n: wind from the west, one curlew, a train far away."; done >"$files/Notes.txt"
  id=$("$cli" --data-dir "$profile" create "Field archive" | grep -oE '"id": *"[^"]+"' | head -1 | cut -d'"' -f4)
  "$cli" --data-dir "$profile" add "$id" "$files/Field recordings" "$files"/*.pdf "$files/Notes.txt" >/dev/null
}

# script LINES: AppleScript for the window of the running Nova.
script() { osascript -e 'tell application "System Events" to tell process "nova"' -e "$1" -e 'end tell'; }

press() { script "keystroke \"$1\" using command down"; sleep "$SHORTCUT_PAUSE"; }
code() { local n; for ((n = 0; n < ${2:-1}; n++)); do script "key code $1"; sleep 0.6; done; }
write() { script "keystroke \"$1\""; sleep "$SHORTCUT_PAUSE"; }

# click NAME: press the button with this name, however deep it is.
click() { script "repeat with one in (get entire contents of window 1)
try
if class of one is button and (name of one is \"$1\" or description of one is \"$1\") then
click one
return
end if
end try
end repeat
error \"There is no button $1.\""; sleep "$SHORTCUT_PAUSE"; }

# Every page, a preview, the pane below the list, search, settings and the forms.
tour() {
  code 125 3 # Down, through the files
  press l; write "Scan"; code 53 # Escape clears the search
  sleep "$SHORTCUT_PAUSE"
  press l; write "Notes"; code 125
  click Preview; click "Close preview"
  press l; code 53
  press n; write "Family photos"
  press f
  press p
  press ,; code 125 4; code 53 # Settings, section by section
}

# place X Y W H
place() { script "set position of window 1 to {$1, $2}
set size of window 1 to {$3, $4}
set frontmost to true"; }

# wait_for SECONDS COMMAND...
wait_for() { local end=$((SECONDS + $1)); shift; until "$@" >/dev/null 2>&1; do [ $SECONDS -lt $end ] || return 1; sleep 0.3; done; }

main() {
  local app="$ROOT/target/mac/Nova.app" cli="$ROOT/target/mac/nova-cli" out="$ROOT/target/mac/nova.mov"
  local profile="" size=1280x760
  while [ $# -gt 0 ]; do
    case $1 in
      --app) app=$2 ;; --cli) cli=$2 ;; --out) out=$2 ;; --profile) profile=$2 ;; --size) size=$2 ;;
      *) sed -n '2,/^set /p' "${BASH_SOURCE[0]}" | sed '$d;s/^# \{0,1\}//'; [ "$1" = --help ]; return ;;
    esac
    shift 2
  done
  [ "$(uname)" = Darwin ] || { echo "This needs a Mac." >&2; return 1; }
  if pgrep -xq nova; then echo "Quit Nova first." >&2; return 1; fi
  WORK=$(mktemp -d)
  if [ -z "$profile" ]; then
    profile="$WORK/profile"
    export NOVA_KEYSTORE=0 NOVA_INTERNET=0 NOVA_NO_LAN=1
    demo "$cli" "$profile" "$WORK/files"
  fi
  NOVA_DATA_DIR=$profile "$app/Contents/MacOS/nova" &
  NOVA=$!
  trap 'kill $NOVA 2>/dev/null || true; rm -rf "$WORK"' EXIT
  wait_for 20 script "get position of window 1"
  local w=${size%x*} h=${size#*x}
  place 80 60 "$w" "$h"
  sleep 1
  mkdir -p "$(dirname "$out")"
  rm -f "$out"
  # Without job control, a program in the background would not get the interrupt.
  set -m
  screencapture -v -x -R "80,60,$w,$h" "$out" </dev/null &
  local camera=$!
  set +m
  sleep 1.5
  tour
  # The recording ends in good order when it is interrupted.
  kill -INT $camera
  wait $camera || true
  press q
  echo "$out"
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then main "$@"; fi
