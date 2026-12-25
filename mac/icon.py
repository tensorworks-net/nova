#!/usr/bin/env python3
"""Make Nova.icns from the logo.

python3 mac/icon.py [--svg LOGO] [--out FILE] [--chrome PROGRAM]

The result is in the repository. Run this again after the logo changes. Chrome or Chromium draws the sizes."""
import argparse
import pathlib
import struct
import subprocess
import tempfile

HERE = pathlib.Path(__file__).resolve().parent
# The kinds of picture in the file, by size in pixels.
KINDS = {16: [b"icp4"], 32: [b"icp5", b"ic11"], 64: [b"icp6", b"ic12"], 128: [b"ic07"], 256: [b"ic08", b"ic13"], 512: [b"ic09", b"ic14"], 1024: [b"ic10"]}


def page(svg, size):
    """The logo on the rounded tile that icons have on a Mac, with the margin that Apple's grid leaves."""
    tile, edge, radius, logo = (size * part for part in (0.805, 0.0975, 0.18, 0.56))
    return f"""<style>*{{margin:0}}body{{width:{size}px;height:{size}px;position:relative}}
div{{position:absolute;left:{edge}px;top:{edge}px;width:{tile}px;height:{tile}px;border-radius:{radius}px;
background:linear-gradient(#fff,#e9eef7);box-shadow:0 {size * .01}px {size * .02}px #0004;display:grid;place-items:center}}
svg{{width:{logo}px;height:{logo}px}}</style><div>{svg}</div>"""


def draw(chrome, svg, size, folder):
    source, target = folder / f"{size}.html", folder / f"{size}.png"
    source.write_text(page(svg, size))
    # Small windows are not possible everywhere, so all sizes are scaled from one window.
    subprocess.run([chrome, "--headless", "--password-store=basic", f"--user-data-dir={folder / 'profile'}", "--no-sandbox", "--disable-gpu", "--hide-scrollbars",
                    "--default-background-color=00000000", f"--window-size={size},{size}",
                    f"--screenshot={target}", source.as_uri()], check=True, capture_output=True)
    data = target.read_bytes()
    got = struct.unpack(">II", data[16:24])
    if got != (size, size):
        raise SystemExit(f"Chrome drew {got} instead of {size}")
    return data


def pack(pictures):
    parts = b"".join(kind + struct.pack(">I", len(data) + 8) + data
                     for size, data in pictures.items() for kind in KINDS[size])
    return b"icns" + struct.pack(">I", len(parts) + 8) + parts


def main():
    options = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    options.add_argument("--svg", type=pathlib.Path, default=HERE.parent / "crates/nova-desktop/icons/nova.svg")
    options.add_argument("--out", type=pathlib.Path, default=HERE / "Nova.icns")
    options.add_argument("--chrome", default="google-chrome")
    args = options.parse_args()
    with tempfile.TemporaryDirectory(dir=pathlib.Path.home()) as folder:
        svg = args.svg.read_text()
        args.out.write_bytes(pack({size: draw(args.chrome, svg, size, pathlib.Path(folder)) for size in KINDS}))
    print(args.out)


if __name__ == "__main__":
    main()
