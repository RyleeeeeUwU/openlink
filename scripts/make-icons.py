#!/usr/bin/env python3
"""Makes every icon from assets/logo.svg. Needs ffmpeg; the results are checked in, so this only
has to run when the logo changes:

    python scripts/make-icons.py

The logo is a white line drawing on nothing, so it gets the desktop window's dark background to
show on any desktop, taskbar or launcher. Its lines are 2% as wide as it is tall: small icons
draw them thicker, or they would fade to grey.
"""

import base64
import pathlib
import re
import struct
import subprocess
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
ASSETS = ROOT / "assets"
RES = ROOT / "crates/openlink-quest/android/res"
BACKGROUND = "0x16181c"
# Room around the logo while its lines are thickened (pixels of the original).
PAD = 60


def ffmpeg(*args):
    subprocess.run(["ffmpeg", "-v", "error", "-y", *map(str, args)], check=True)


def logo_png(out):
    """The picture inside the SVG (which is only a wrapper for it), as a mask with a margin."""
    data = re.search(r"data:image/png;base64,([^\"]+)", (ASSETS / "logo.svg").read_text())[1]
    raw = out.with_suffix(".raw.png")
    raw.write_bytes(base64.b64decode(data))
    ffmpeg("-i", raw, "-vf", f"format=rgba,pad=iw+{2 * PAD}:ih+{2 * PAD}:{PAD}:{PAD}:black@0,alphaextract", out)


def icon(mask, out, size, height, thicker=0, background=BACKGROUND, rounded=0.0):
    """`size` square, the logo `height` of it tall, its lines `thicker` original pixels wider on
    each side. Without a background, the logo alone."""
    # Alternating a square with a diamond grows the lines about evenly in every direction.
    grow = "".join("dilation," if i % 2 else "dilation=coordinates=90," for i in range(thicker))
    tall = round(size * height)
    # The margin scales along with the logo.
    padded = f"-1:round({tall}*(ih/(ih-{2 * PAD})))"
    alpha = "255"
    if rounded:
        # Drawn 1 pixel soft: the distance from a rounded square's edge.
        r, h = size * rounded, size / 2
        d = f"hypot(max(abs(X+0.5-{h})-{h - r},0),max(abs(Y+0.5-{h})-{h - r},0))"
        alpha = f"255*clip({r}-{d}+0.5,0,1)"
    if background is None:
        background, alpha = "white", "0"
    graph = (
        f"[1]{grow}scale={padded}:flags=area,format=gray[m];"
        f"color=white:s=8x8[w];[w][m]scale2ref=iw:ih[w2][m2];[w2]format=rgba[w3];[w3][m2]alphamerge[l];"
        f"[0]format=rgba,geq=r='r(X,Y)':g='g(X,Y)':b='b(X,Y)':a='{alpha}'[b];"
        f"[b][l]overlay=(W-w)/2:(H-h)/2:format=rgb"
    )
    out.parent.mkdir(parents=True, exist_ok=True)
    ffmpeg("-f", "lavfi", "-i", f"color=c={background}:s={size}x{size}", "-i", mask,
           "-filter_complex", graph, "-frames:v", "1", "-pix_fmt", "rgba", out)


def ico(pngs, out):
    """A Windows .ico of PNG images, smallest first."""
    images = [(p.read_bytes(), size) for size, p in pngs]
    head, body = struct.pack("<HHH", 0, 1, len(images)), b""
    for data, size in images:
        head += struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(data), 6 + 16 * len(images) + len(body))
        body += data
    out.write_bytes(head + body)


def main():
    with tempfile.TemporaryDirectory() as tmp:
        tmp = pathlib.Path(tmp)
        mask = tmp / "logo.png"
        logo_png(mask)

        sizes = []
        for size in (16, 20, 24, 32, 40, 48, 64, 128, 256):
            png = tmp / f"{size}.png"
            thicker = 50 if size <= 24 else 34 if size <= 40 else 20 if size <= 64 else 8
            icon(mask, png, size, 0.8, thicker, rounded=0.2)
            sizes.append((size, png))
        ico(sizes, ASSETS / "openlink.ico")
        # The window's icon, which the window system scales down itself.
        icon(mask, ASSETS / "icon.png", 256, 0.84, 24, rounded=0.2)

        # Quest: an adaptive icon, whose foreground must stay within the middle 61% of its canvas
        # (the launcher cuts the rest to its own shape), and a plain one for tools that list APKs.
        icon(mask, RES / "drawable-xxxhdpi/ic_launcher_foreground.png", 432, 0.58, 10, background=None)
        icon(mask, RES / "mipmap-xxxhdpi/ic_launcher.png", 192, 0.8, 12)


if __name__ == "__main__":
    main()
