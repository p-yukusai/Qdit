#!/usr/bin/env python3
"""Regenerate Qdit's platform icon set and splash art from the source artwork.

Sources (checked in under assets/):
    iconReplacement.webp   square character artwork used for every app icon
    splashReplacement.webp wide artwork used for the launch splash

Outputs:
    assets/icon.png            1024px master (rounded, transparent corners)
    assets/icon-512.png        512px
    assets/icon-256.png        256px
    assets/icon-128.png        128px (also embedded in the UI / window icon)
    assets/icon-64.png         64px
    assets/icon-32.png         32px
    assets/icon.ico            Windows icon (16..256 PNG entries)
    assets/icon.icns           macOS icon bundle
    assets/mascot.png          512px character art for the About window
    assets/mascot.webp         lossless WebP used by the About window
    assets/splash.png          1600px splash artwork
    assets/splash.webp         lossless WebP used by the launch splash
    assets/icon-128.webp       lossless WebP embedded in the UI

Usage:  python tools/make_icons.py
"""

from __future__ import annotations

import struct
from pathlib import Path

from PIL import Image, ImageDraw

ROOT = Path(__file__).resolve().parent.parent
ASSETS = ROOT / "assets"

ICON_SOURCE = ASSETS / "iconReplacement.webp"
SPLASH_SOURCE = ASSETS / "splashReplacement.webp"

ICO_SIZES = [16, 24, 32, 48, 64, 128, 256]
PNG_SIZES = [512, 256, 128, 64, 32]

# macOS icns type -> pixel size
ICNS_TYPES = [
    (b"ic07", 128),
    (b"ic08", 256),
    (b"ic09", 512),
    (b"ic10", 1024),
    (b"ic11", 32),
    (b"ic12", 64),
    (b"ic13", 256),
    (b"ic14", 512),
]

MASTER = 1024
# The artwork is full bleed; leave a small transparent gutter and round the
# corners so the icon reads as a modern app tile on every platform.
INSET_RATIO = 0.035
RADIUS_RATIO = 0.215


def rounded_mask(size: int, radius: int) -> Image.Image:
    """Anti-aliased rounded square mask at 4x supersampling."""
    ss = 4
    big = Image.new("L", (size * ss, size * ss), 0)
    draw = ImageDraw.Draw(big)
    draw.rounded_rectangle(
        (0, 0, size * ss - 1, size * ss - 1), radius=radius * ss, fill=255
    )
    return big.resize((size, size), Image.LANCZOS)


def build_master() -> Image.Image:
    art = Image.open(ICON_SOURCE).convert("RGBA")
    inset = round(MASTER * INSET_RATIO)
    side = MASTER - inset * 2
    art = art.resize((side, side), Image.LANCZOS)

    radius = round(side * RADIUS_RATIO)
    art.putalpha(Image.composite(art.getchannel("A"), Image.new("L", art.size, 0), rounded_mask(side, radius)))

    master = Image.new("RGBA", (MASTER, MASTER), (0, 0, 0, 0))
    master.paste(art, (inset, inset), art)
    return master


def resized(master: Image.Image, size: int) -> Image.Image:
    # Resize in premultiplied space so the transparent gutter stays clean.
    return master.convert("RGBa").resize((size, size), Image.LANCZOS).convert("RGBA")


def write_ico(master: Image.Image, path: Path) -> None:
    images = [resized(master, size) for size in ICO_SIZES]
    largest = images[-1]
    largest.save(
        path,
        format="ICO",
        sizes=[(size, size) for size in ICO_SIZES],
        append_images=images[:-1],
    )


def write_icns(master: Image.Image, path: Path) -> None:
    body = bytearray()
    cache: dict[int, bytes] = {}
    for kind, size in ICNS_TYPES:
        if size not in cache:
            cache[size] = png_bytes(resized(master, size))
        data = cache[size]
        body += kind
        body += struct.pack(">I", len(data) + 8)
        body += data
    path.write_bytes(b"icns" + struct.pack(">I", len(body) + 8) + bytes(body))


def png_bytes(image: Image.Image) -> bytes:
    from io import BytesIO

    buffer = BytesIO()
    image.save(buffer, format="PNG", optimize=True)
    return buffer.getvalue()


def save_lossless_webp(image: Image.Image, path: Path) -> None:
    image.save(path, format="WEBP", lossless=True, quality=100, method=6)


def main() -> None:
    master = build_master()
    master.save(ASSETS / "icon.png", optimize=True)
    for size in PNG_SIZES:
        resized(master, size).save(ASSETS / f"icon-{size}.png", optimize=True)
    save_lossless_webp(resized(master, 128), ASSETS / "icon-128.webp")
    write_ico(master, ASSETS / "icon.ico")
    write_icns(master, ASSETS / "icon.icns")

    art = Image.open(ICON_SOURCE).convert("RGBA")
    mascot = art.resize((512, 512), Image.LANCZOS)
    mascot.save(ASSETS / "mascot.png", optimize=True)
    save_lossless_webp(mascot, ASSETS / "mascot.webp")

    splash = Image.open(SPLASH_SOURCE).convert("RGB")
    width = 1600
    height = round(splash.height * width / splash.width)
    splash = splash.resize((width, height), Image.LANCZOS)
    splash.save(ASSETS / "splash.png", optimize=True)
    save_lossless_webp(splash, ASSETS / "splash.webp")

    print("wrote icon.png, icon-{512,256,128,64,32}.png, icon-128.webp, icon.ico, icon.icns")
    print("wrote mascot.png/webp, splash.png/webp")


if __name__ == "__main__":
    main()
