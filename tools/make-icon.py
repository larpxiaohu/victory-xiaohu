#!/usr/bin/env python3
"""Generate the original Xiaohu application icon assets.

Outputs:
  assets/xiaohu.png  (256x256 RGBA)
  assets/xiaohu.ico  (16, 24, 32, 48, 64, 128, 256 px)

Palette matches the in-game F1 menu / overlay (`crates/xiaohu-gpu/src/overlay/`):
  - Deep obsidian tile: #10131E .. #14161A with top warm-amber-to-slate rim
    (#D4A03E -> #363E54)
  - Faceted amber "X" monogram: #FFDA68 (highlight), #FAB022 (mid),
    #EA8A12 (deep), #F8AE24 (ambient glow)

Replace assets/xiaohu.ico and assets/xiaohu.png directly if swapping in custom art.
"""

from __future__ import annotations

import io
import math
import struct
from pathlib import Path
from PIL import Image, ImageDraw, ImageFilter

SIZES = (16, 24, 32, 48, 64, 128, 256)
CANVAS = 1024  # 4x supersampling for crisp anti-aliased edges

# Exact overlay palette from crates/xiaohu-gpu/src/overlay/
OBSIDIAN_TOP = (24, 27, 36)       # subtle top lift around #14161A
OBSIDIAN_MID = (20, 22, 26)       # #14161A
OBSIDIAN_BOT = (16, 19, 30)       # #10131E (menu_ui.rs shell)

RIM_WARM = (212, 160, 62)         # #D4A03E (menu_ui.rs border warm)
RIM_SLATE = (54, 62, 84)          # #363E54 (menu_ui.rs border cool)

GOLD_HI = (255, 218, 104, 255)    # #FFDA68 (overlay.rs gold_hi)
GOLD_MID = (250, 176, 34, 255)    # #FAB022 (overlay.rs gold_mid)
GOLD_DEEP = (234, 138, 18, 255)   # #EA8A12 (overlay.rs gold_deep)
GOLD_GLOW = (248, 174, 36)        # #F8AE24 (overlay.rs glow_dot)
GOLD_SHIMMER = (255, 232, 148, 255)


def lerp(a: float, b: float, t: float) -> float:
    return a + (b - a) * t


def lerp_rgb(c0: tuple[int, int, int], c1: tuple[int, int, int], t: float) -> tuple[int, int, int]:
    t = max(0.0, min(1.0, t))
    return (
        int(round(lerp(c0[0], c1[0], t))),
        int(round(lerp(c0[1], c1[1], t))),
        int(round(lerp(c0[2], c1[2], t))),
    )


def build_rounded_tile_layer(size: int) -> Image.Image:
    """Render the obsidian rounded-square tile with subtle ambient glow and amber-to-slate rim."""
    pad = int(round(size * 0.045))
    x0, y0 = pad, pad
    x1, y1 = size - pad, size - pad
    radius = int(round(size * 0.21))
    rim_w = max(2, int(round(size * 0.022)))

    # 1. Outer tile mask & inner fill mask (for clean crisp border)
    outer_mask = Image.new("L", (size, size), 0)
    ImageDraw.Draw(outer_mask).rounded_rectangle([x0, y0, x1, y1], radius=radius, fill=255)

    inner_mask = Image.new("L", (size, size), 0)
    ImageDraw.Draw(inner_mask).rounded_rectangle(
        [x0 + rim_w, y0 + rim_w, x1 - rim_w, y1 - rim_w],
        radius=max(1, radius - rim_w),
        fill=255,
    )

    # 2. Vertical gradient fill for obsidian interior + warm amber rim gradient
    # Construct 1D column gradients and stretch horizontally for speed, then add radial ambient glow.
    bg_col = Image.new("RGBA", (1, size))
    rim_col = Image.new("RGBA", (1, size))
    bg_px = bg_col.load()
    rim_px = rim_col.load()
    span = max(1, y1 - y0)
    for y in range(size):
        ny = max(0.0, min(1.0, (y - y0) / span))
        if ny < 0.45:
            rgb = lerp_rgb(OBSIDIAN_TOP, OBSIDIAN_MID, ny / 0.45)
        else:
            rgb = lerp_rgb(OBSIDIAN_MID, OBSIDIAN_BOT, (ny - 0.45) / 0.55)
        bg_px[0, y] = (*rgb, 255)

        # Warm amber rim along top, tapering cleanly into slate-navy toward the bottom
        warm = pow(max(0.0, 1.0 - ny * 1.35), 1.65)
        rim_rgb = lerp_rgb(RIM_SLATE, RIM_WARM, warm)
        rim_px[0, y] = (*rim_rgb, 255)

    bg = bg_col.resize((size, size), Image.Resampling.NEAREST)
    rim = rim_col.resize((size, size), Image.Resampling.NEAREST)

    tile = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    tile.paste(rim, (0, 0), outer_mask)
    tile.paste(bg, (0, 0), inner_mask)

    # 3. Soft warm ambient glow centered behind the X monogram (clipped to inner tile)
    glow_small = 128
    glow = Image.new("RGBA", (glow_small, glow_small), (0, 0, 0, 0))
    gpx = glow.load()
    cx = glow_small * 0.5
    cy = glow_small * 0.46
    max_r = glow_small * 0.44
    for gy in range(glow_small):
        dy = gy - cy
        for gx in range(glow_small):
            dx = gx - cx
            d = math.hypot(dx, dy) / max_r
            if d < 1.0:
                falloff = pow(1.0 - d, 2.2)
                alpha = int(round(58 * falloff))
                if alpha > 0:
                    gpx[gx, gy] = (*GOLD_GLOW, alpha)
    glow_full = glow.resize((size, size), Image.Resampling.BICUBIC)
    glow_clipped = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    glow_clipped.paste(glow_full, (0, 0), inner_mask)
    tile = Image.alpha_composite(tile, glow_clipped)

    return tile


def render_master(size: int = CANVAS) -> Image.Image:
    """Render the master RGBA icon at `size x size`."""
    img = build_rounded_tile_layer(size)

    # Coordinate helper mapping the 24x24 geometric X monogram space into the tile
    # with balanced optical padding so small (16px) and large (256px) sizes stay bold.
    margin = size * 0.175
    span = size - 2.0 * margin

    def pt(x: float, y: float) -> tuple[float, float]:
        return (margin + (x / 24.0) * span, margin + (y / 24.0) * span)

    # Main geometric X silhouette (matches the launcher titlebar monogram proportions,
    # slightly thickened for crisp legibility down to 16x16 taskbar icons).
    x_outline = [
        pt(1.6, 2.2),
        pt(8.4, 2.2),
        pt(12.0, 8.3),
        pt(15.6, 2.2),
        pt(22.4, 2.2),
        pt(15.6, 12.0),
        pt(22.4, 21.8),
        pt(15.6, 21.8),
        pt(12.0, 15.7),
        pt(8.4, 21.8),
        pt(1.6, 21.8),
        pt(8.4, 12.0),
    ]

    # Drop shadow behind the X for depth on obsidian glass
    shadow = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    sh_off = size * 0.018
    sh_poly = [(px, py + sh_off) for px, py in x_outline]
    ImageDraw.Draw(shadow).polygon(sh_poly, fill=(4, 6, 12, 165))
    shadow = shadow.filter(ImageFilter.GaussianBlur(radius=size * 0.024))
    img = Image.alpha_composite(img, shadow)

    # Faceted amber X built inside its clean silhouette mask
    x_layer = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    xd = ImageDraw.Draw(x_layer)

    # Base amber body
    xd.polygon(x_outline, fill=GOLD_MID)

    # Facet 1: upper-right wing & top-left bevel catch bright highlight gold
    xd.polygon(
        [pt(12.0, 8.3), pt(15.6, 2.2), pt(22.4, 2.2), pt(15.6, 12.0), pt(12.0, 12.0)],
        fill=GOLD_HI,
    )
    xd.polygon(
        [pt(1.6, 2.2), pt(8.4, 2.2), pt(12.0, 8.3), pt(12.0, 12.0), pt(8.4, 12.0)],
        fill=(252, 192, 56, 255),
    )

    # Facet 2: lower-left wing & lower-right bevel carry deeper warm amber
    xd.polygon(
        [pt(8.4, 12.0), pt(12.0, 12.0), pt(12.0, 15.7), pt(8.4, 21.8), pt(1.6, 21.8)],
        fill=GOLD_DEEP,
    )
    xd.polygon(
        [pt(12.0, 12.0), pt(15.6, 12.0), pt(22.4, 21.8), pt(15.6, 21.8), pt(12.0, 15.7)],
        fill=GOLD_MID,
    )

    # Subtle specular top-edge sheen across both upper tips
    xd.polygon([pt(15.6, 2.2), pt(22.4, 2.2), pt(21.1, 4.1), pt(14.7, 4.1)], fill=GOLD_SHIMMER)
    xd.polygon([pt(1.6, 2.2), pt(8.4, 2.2), pt(9.3, 4.1), pt(2.9, 4.1)], fill=GOLD_HI)

    # Top and bottom diamond/chevron accents matching the launcher monogram
    xd.polygon([pt(9.9, 2.2), pt(14.1, 2.2), pt(12.0, 6.0)], fill=GOLD_HI)
    xd.polygon([pt(9.9, 21.8), pt(14.1, 21.8), pt(12.0, 18.0)], fill=GOLD_DEEP)

    # Soft central highlight diamond composited cleanly (no alpha overwrite)
    center_layer = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    ImageDraw.Draw(center_layer).polygon(
        [pt(12.0, 9.4), pt(14.1, 12.0), pt(12.0, 14.6), pt(9.9, 12.0)],
        fill=(255, 232, 148, 72),
    )
    x_layer = Image.alpha_composite(x_layer, center_layer)

    img = Image.alpha_composite(img, x_layer)
    return img


def encode_ico_dib(im: Image.Image) -> bytes:
    """Encode a square RGBA Pillow image (< 256px) as a 32-bit BGRA ICO DIB + AND mask."""
    w, h = im.size
    rgba = im.convert("RGBA").tobytes()
    # BMP DIB stores rows bottom-up, BGRA order
    xor_rows = bytearray()
    for y in range(h - 1, -1, -1):
        row = rgba[y * w * 4 : (y + 1) * w * 4]
        for x in range(0, w * 4, 4):
            r, g, b, a = row[x], row[x + 1], row[x + 2], row[x + 3]
            xor_rows.extend((b, g, r, a))

    # 1-bit AND mask, rows bottom-up, padded to 4-byte boundary
    and_stride = ((w + 31) // 32) * 4
    and_rows = bytearray(and_stride * h)
    for y in range(h):
        src_y = h - 1 - y
        for x in range(w):
            a = rgba[(src_y * w + x) * 4 + 3]
            if a == 0:
                and_rows[y * and_stride + (x // 8)] |= 0x80 >> (x % 8)

    # BITMAPINFOHEADER (40 bytes): height is 2*h because ICO DIB includes XOR + AND masks
    header = struct.pack(
        "<IIIHHIIIIII",
        40,              # biSize
        w,               # biWidth
        h * 2,           # biHeight (XOR + AND)
        1,               # biPlanes
        32,              # biBitCount
        0,               # biCompression (BI_RGB)
        len(xor_rows) + len(and_rows),
        0, 0, 0, 0,
    )
    return header + bytes(xor_rows) + bytes(and_rows)


def encode_ico_png(im: Image.Image) -> bytes:
    """Encode a square RGBA Pillow image as PNG bytes (standard for 256x256 ICO frames)."""
    buf = io.BytesIO()
    im.convert("RGBA").save(buf, format="PNG", optimize=True)
    return buf.getvalue()


def save_ico(frames: list[Image.Image], path: Path) -> None:
    """Write a multi-resolution Windows .ico file (DIB for <256px, PNG for 256px)."""
    payloads: list[tuple[int, int, bytes]] = []
    for im in frames:
        w, h = im.size
        data = encode_ico_png(im) if (w >= 256 or h >= 256) else encode_ico_dib(im)
        payloads.append((w, h, data))

    count = len(payloads)
    header = struct.pack("<HHH", 0, 1, count)
    offset = 6 + 16 * count
    entries = bytearray()
    for w, h, data in payloads:
        bw = 0 if w >= 256 else w
        bh = 0 if h >= 256 else h
        entries.extend(struct.pack("<BBBBHHII", bw, bh, 0, 0, 1, 32, len(data), offset))
        offset += len(data)

    with path.open("wb") as f:
        f.write(header)
        f.write(entries)
        for _, _, data in payloads:
            f.write(data)


def main() -> None:
    repo = Path(__file__).resolve().parent.parent
    assets = repo / "assets"
    assets.mkdir(parents=True, exist_ok=True)

    master = render_master(CANVAS)
    frames = [master.resize((s, s), Image.Resampling.LANCZOS) for s in SIZES]

    png_path = assets / "xiaohu.png"
    ico_path = assets / "xiaohu.ico"

    frames[-1].save(png_path, format="PNG", optimize=True)
    save_ico(frames, ico_path)

    # Verify ICO header entries
    raw = ico_path.read_bytes()
    reserved, ico_type, count = struct.unpack_from("<HHH", raw, 0)
    assert reserved == 0 and ico_type == 1 and count == len(SIZES)
    found = []
    for i in range(count):
        bw, bh, _, _, _, bpp, size_bytes, _ = struct.unpack_from("<BBBBHHII", raw, 6 + 16 * i)
        found.append((256 if bw == 0 else bw, 256 if bh == 0 else bh, bpp, size_bytes))
    print(f"Wrote {png_path} ({png_path.stat().st_size} bytes)")
    print(f"Wrote {ico_path} ({ico_path.stat().st_size} bytes), {count} sizes: {[f[0] for f in found]}")


if __name__ == "__main__":
    main()
