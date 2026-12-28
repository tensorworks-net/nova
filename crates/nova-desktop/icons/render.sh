#!/bin/bash
# Export native icons. Pass a directory to also export a browser icon set.
set -eu
web=${1:+$(realpath -m "$1")}
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

gdk-pixbuf-thumbnailer -s 512 nova.svg "$tmp/nova.png"
gdk-pixbuf-thumbnailer -s 144 menubar.svg "$tmp/menu.png"
resize() {
    convert "$tmp/$1.png" -filter Lanczos -resize "$2"x"$2" -depth 8 -strip "PNG32:$3"
}
resize menu 36 menubar.png
resize nova 144 ../../../docs/nova.png
# Published 0.2.0 READMEs on crates.io resolve the image relative to each crate.
for crate in nova-cli nova-core; do
    mkdir -p "../../$crate/docs"
    cp ../../../docs/nova.png "../../$crate/docs/nova.png"
done
sizes=(256 128 96 80 72 64 60 56 48 40 36 32 28 24 20 16)
frames=()
for size in "${sizes[@]}"; do
    resize nova "$size" "$tmp/$size.png"
    frames+=("$tmp/$size.png")
done
cp "$tmp/256.png" nova.png
convert "${frames[@]}" nova.ico
if [[ -n "$web" ]]; then
    mkdir -p "$web"
    cp nova.svg "$web/favicon.svg"
    convert "$tmp/48.png" "$tmp/32.png" "$tmp/16.png" "$web/favicon.ico"
    for size in 16 32 48; do
        cp "$tmp/$size.png" "$web/favicon-$size.png"
    done
    resize nova 192 "$web/favicon-192.png"
    resize nova 512 "$web/favicon-512.png"
    convert "$tmp/nova.png" -resize 148x148 -gravity center -background white -extent 180x180 -alpha remove -strip "$web/apple-touch-icon.png"
fi
