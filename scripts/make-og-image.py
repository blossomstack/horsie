#!/usr/bin/env python3
"""Compose the 1200x630 social preview card (docs/images/og-image.png).

Requires Pillow (`python3 -m pip install pillow`, ideally in a throwaway venv).

    python3 scripts/make-og-image.py \
        --screenshot docs/images/hero.png \
        --icon crates/app/assets/AppIcon.png \
        --out docs/images/og-image.png

The hero screenshot should come from the synthetic demo data produced by
scripts/seed-demo-space.py, never from a real Horsie data directory.
"""

from __future__ import annotations

import argparse
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter, ImageFont

W, H = 1200, 630
SCALE = 2  # render at 2x, then downsample for crisp edges

FONT_CANDIDATES = [
    "/System/Library/Fonts/SFNS.ttf",
    "/System/Library/Fonts/HelveticaNeue.ttc",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
]


def font(size: int, weight: str) -> ImageFont.FreeTypeFont:
    for path in FONT_CANDIDATES:
        if not Path(path).exists():
            continue
        f = ImageFont.truetype(path, size * SCALE)
        try:
            f.set_variation_by_name(weight)
        except (OSError, ValueError, AttributeError):
            pass
        return f
    return ImageFont.load_default(size * SCALE)


def rounded_mask(size: tuple[int, int], radius: int) -> Image.Image:
    mask = Image.new("L", size, 0)
    ImageDraw.Draw(mask).rounded_rectangle((0, 0, size[0] - 1, size[1] - 1), radius, fill=255)
    return mask


def background() -> Image.Image:
    w, h = W * SCALE, H * SCALE
    bg = Image.new("RGB", (w, h), (10, 10, 12))
    # Soft warm glow behind the screenshot and a cool one top-left.
    glow = Image.new("RGB", (w, h), (0, 0, 0))
    d = ImageDraw.Draw(glow)
    d.ellipse((int(w * 0.45), int(h * 0.05), int(w * 1.25), int(h * 1.3)), fill=(120, 72, 20))
    d.ellipse((int(-w * 0.25), int(-h * 0.5), int(w * 0.45), int(h * 0.55)), fill=(34, 40, 78))
    glow = glow.filter(ImageFilter.GaussianBlur(160 * SCALE // 2))
    return Image.blend(bg, glow, 0.55)


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--screenshot", required=True)
    ap.add_argument("--icon", required=True)
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    card = background().convert("RGBA")
    draw = ImageDraw.Draw(card)
    s = SCALE

    # Left column: icon, wordmark, tagline.
    x0 = 64 * s
    icon = Image.open(args.icon).convert("RGBA").resize((96 * s, 96 * s), Image.LANCZOS)
    card.alpha_composite(icon, (x0 - 8 * s, 92 * s))

    draw.text((x0, 206 * s), "Horsie", font=font(76, "Bold"), fill=(255, 255, 255))
    tagline = ["Your local-first", "AI agent workbench"]
    y = 312 * s
    for line in tagline:
        draw.text((x0, y), line, font=font(34, "Semibold"), fill=(228, 228, 232))
        y += 44 * s
    draw.text((x0, 420 * s), "Spaces · Kanban · Comms · Pages", font=font(21, "Medium"), fill=(168, 168, 178))
    draw.text((x0, 452 * s), "for coding agents you already use.", font=font(21, "Medium"), fill=(168, 168, 178))

    # Footer chip.
    chip_font = font(18, "Semibold")
    chip = "Open source · MIT · horsie.dev"
    tw = draw.textlength(chip, font=chip_font)
    cx, cy = x0, 530 * s
    overlay = Image.new("RGBA", card.size, (0, 0, 0, 0))
    ImageDraw.Draw(overlay).rounded_rectangle((cx, cy, cx + tw + 32 * s, cy + 40 * s), 20 * s,
                                              fill=(255, 255, 255, 18), outline=(255, 255, 255, 60), width=s)
    card.alpha_composite(overlay)
    draw = ImageDraw.Draw(card)
    draw.text((cx + 16 * s, cy + 9 * s), chip, font=chip_font, fill=(236, 236, 240))

    # Right: hero screenshot in a window frame, bleeding off the right/bottom edges.
    shot = Image.open(args.screenshot).convert("RGBA")
    target_w = 860 * s
    target_h = round(shot.height * target_w / shot.width)
    shot = shot.resize((target_w, target_h), Image.LANCZOS)
    bar = 30 * s
    frame = Image.new("RGBA", (target_w, target_h + bar), (28, 28, 31, 255))
    frame.alpha_composite(shot, (0, bar))
    fd = ImageDraw.Draw(frame)
    for i, color in enumerate([(255, 95, 87), (254, 188, 46), (40, 200, 64)]):
        cx_ = 18 * s + i * 20 * s
        fd.ellipse((cx_ - 6 * s, bar // 2 - 6 * s, cx_ + 6 * s, bar // 2 + 6 * s), fill=color)
    radius = 14 * s
    frame.putalpha(rounded_mask(frame.size, radius))

    fx, fy = 500 * s, 96 * s
    shadow = Image.new("RGBA", card.size, (0, 0, 0, 0))
    ImageDraw.Draw(shadow).rounded_rectangle(
        (fx, fy + 18 * s, fx + frame.width, fy + 18 * s + frame.height), radius, fill=(0, 0, 0, 190))
    shadow = shadow.filter(ImageFilter.GaussianBlur(28 * s))
    card.alpha_composite(shadow)
    border = Image.new("RGBA", frame.size, (0, 0, 0, 0))
    ImageDraw.Draw(border).rounded_rectangle((0, 0, frame.width - 1, frame.height - 1), radius,
                                             outline=(255, 255, 255, 40), width=s)
    frame.alpha_composite(border)
    card.alpha_composite(frame, (fx, fy))

    out = card.convert("RGB").resize((W, H), Image.LANCZOS)
    out.save(args.out, optimize=True)
    print(f"wrote {args.out} ({out.width}x{out.height})")


if __name__ == "__main__":
    main()
