#!/bin/bash
# Export native icons. Pass a directory to also export a browser icon set.
set -eu
web=${1:+$(realpath -m "$1")}
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# librsvg does not consistently evaluate viewport media queries.
sed '/<style>/,/<\/style>/d; s/id="full"/id="full" display="none"/' nova.svg > "$tmp/compact.svg"
gdk-pixbuf-thumbnailer -s 1024 nova.svg "$tmp/full.png"
gdk-pixbuf-thumbnailer -s 512 "$tmp/compact.svg" "$tmp/compact.png"
gdk-pixbuf-thumbnailer -s 144 menubar.svg "$tmp/menu.png"
resize() {
    convert "$tmp/$1.png" -filter Lanczos -resize "$2"x"$2" -depth 8 -strip "PNG32:$3"
}
resize menu 36 menubar.png
sizes=(256 128 96 80 72 64 60 56 48 40 36 32 28 24 20 16)
frames=()
for size in "${sizes[@]}"; do
    drawing=full
    if (( size <= 24 )); then drawing=compact; fi
    resize "$drawing" "$size" "$tmp/$size.png"
    frames+=("$tmp/$size.png")
done
cp "$tmp/256.png" nova.png
convert "${frames[@]}" nova.ico
if [[ -n "$web" ]]; then
    mkdir -p "$web"
    cp nova.svg "$web/favicon.svg"
    convert "$tmp/48.png" "$tmp/32.png" "$tmp/16.png" "$web/favicon.ico"
    for size in 16 32 48 192 512; do
        if (( size <= 48 )); then
            cp "$tmp/$size.png" "$web/favicon-$size.png"
        else
            resize full "$size" "$web/favicon-$size.png"
        fi
    done
    convert "$tmp/full.png" -resize 148x148 -gravity center -background white -extent 180x180 -alpha remove -strip "$web/apple-touch-icon.png"
fi
