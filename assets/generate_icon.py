#!/usr/bin/env python3
"""Generate the deepai-accounts app icon.

Draws supersampled at 1024x1024, downscales to:
  - deepai-accounts.png   (512x512, desktop entry / icon theme)
  - deepai-accounts.rgba  (256x256 raw RGBA, embedded as the egui window icon)

Re-run after editing:  python3 assets/generate_icon.py
"""
import os

from PIL import Image, ImageDraw, ImageFilter

S = 1024
TOP = (43, 90, 168)
BOTTOM = (10, 24, 48)
ORANGE = (255, 154, 60)
WHITE = (255, 255, 255)


def lerp(a, b, t):
    return tuple(int(a[i] + (b[i] - a[i]) * t) for i in range(3))


def main():
    # diagonal-ish gradient: vertical blend + horizontal lightening
    img = Image.new("RGB", (S, S))
    px = img.load()
    # build via small gradient resized up (fast, smooth)
    small = Image.new("RGB", (64, 64))
    sp = small.load()
    for y in range(64):
        for x in range(64):
            c1 = lerp(TOP, BOTTOM, y / 63)
            c = lerp(c1, (255, 255, 255), (1 - x / 63) * 0.08 * (1 - y / 63))
            sp[x, y] = c
    img = small.resize((S, S), Image.BILINEAR).convert("RGBA")

    d = ImageDraw.Draw(img)
    cx, cy = S // 2, S // 2 - 30

    # soft top-left highlight
    glow = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    gd = ImageDraw.Draw(glow)
    gd.ellipse([-200, -260, 620, 300], fill=(255, 255, 255, 70))
    glow = glow.filter(ImageFilter.GaussianBlur(90))
    img = Image.alpha_composite(img, glow)
    d = ImageDraw.Draw(img)

    # suspension towers
    for tx in (cx - 250, cx + 250):
        d.rectangle([tx - 13, cy - 210, tx + 13, cy + 60], fill=ORANGE)
    # main arc (semicircle-ish band above the deck)
    d.pieslice([cx - 330, cy - 330, cx + 330, cy + 330], start=180, end=360,
               fill=None, outline=ORANGE, width=30)
    # cables: each tower top to its nearest deck end; hangers arc->deck
    d.line([cx - 250, cy - 210, cx - 330, cy + 55], fill=(255, 255, 255, 160), width=7)
    d.line([cx + 250, cy - 210, cx + 330, cy + 55], fill=(255, 255, 255, 160), width=7)
    import math

    for hx in (cx - 160, cx + 160):
        y_arc = cy - int(math.sqrt(330**2 - 160**2))
        d.line([hx, y_arc, hx, cy + 42], fill=(255, 255, 255, 160), width=6)
    # deck
    d.rectangle([cx - 345, cy + 42, cx + 345, cy + 72], fill=ORANGE)
    # nodes: deck ends + arc apex
    for nx, ny in ((cx - 330, cy + 57), (cx, cy - 315), (cx + 330, cy + 57)):
        d.ellipse([nx - 27, ny - 27, nx + 27, ny + 27], fill=ORANGE)
        d.ellipse([nx - 11, ny - 11, nx + 11, ny + 11], fill=WHITE)

    # rounded corners (transparent outside)
    mask = Image.new("L", (S, S), 0)
    md = ImageDraw.Draw(mask)
    md.rounded_rectangle([0, 0, S - 1, S - 1], radius=210, fill=255)
    img.putalpha(mask)

    out = os.path.dirname(os.path.abspath(__file__))
    img.resize((512, 512), Image.LANCZOS).save(os.path.join(out, "deepai-accounts.png"))
    small256 = img.resize((256, 256), Image.LANCZOS)
    with open(os.path.join(out, "deepai-accounts.rgba"), "wb") as f:
        f.write(small256.tobytes())
    print("wrote deepai-accounts.png (512) and deepai-accounts.rgba (256)")


if __name__ == "__main__":
    main()
