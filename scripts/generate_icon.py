#!/usr/bin/env python3
"""Generate NulKast multi-resolution Windows .ico, 256px PNG, 64px RGBA, and .rc file.

Pure Python 3 standard library only (zero external dependencies).
Renders 4x4 supersampled signed-distance-field (SDF) geometry:
  - Transparent exterior outside a Windows 11 rounded squircle (optical margin)
  - Dark obsidian-to-violet gradient badge with cyan->violet->crimson ring
  - Rounded broadcast play wedge + concentric signal arcs + live crimson beacon
"""

import math
import struct
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
ASSETS_DIR = ROOT / "assets"
ASSETS_DIR.mkdir(parents=True, exist_ok=True)


def clamp(v: float, lo: float = 0.0, hi: float = 1.0) -> float:
    return lo if v < lo else (hi if v > hi else v)


def lerp(a: float, b: float, t: float) -> float:
    return a + (b - a) * t


def lerp_rgb(c0: tuple[float, float, float], c1: tuple[float, float, float], t: float) -> tuple[float, float, float]:
    t = clamp(t)
    return (lerp(c0[0], c1[0], t), lerp(c0[1], c1[1], t), lerp(c0[2], c1[2], t))


def blend_over(
    dst: tuple[float, float, float],
    src: tuple[float, float, float],
    alpha: float,
) -> tuple[float, float, float]:
    a = clamp(alpha)
    inv = 1.0 - a
    return (dst[0] * inv + src[0] * a, dst[1] * inv + src[1] * a, dst[2] * inv + src[2] * a)


def sdf_rounded_box(px: float, py: float, bx: float, by: float, r: float) -> float:
    qx = abs(px) - bx + r
    qy = abs(py) - by + r
    outside = math.hypot(max(qx, 0.0), max(qy, 0.0))
    inside = min(max(qx, qy), 0.0)
    return outside + inside - r


def sdf_triangle(
    px: float,
    py: float,
    ax: float,
    ay: float,
    bx: float,
    by: float,
    cx: float,
    cy: float,
) -> float:
    e0x, e0y = bx - ax, by - ay
    e1x, e1y = cx - bx, cy - by
    e2x, e2y = ax - cx, ay - cy

    v0x, v0y = px - ax, py - ay
    v1x, v1y = px - bx, py - by
    v2x, v2y = px - cx, py - cy

    def edge_dist2(ex: float, ey: float, vx: float, vy: float) -> float:
        denom = ex * ex + ey * ey
        t = clamp((vx * ex + vy * ey) / denom) if denom > 0.0 else 0.0
        dx = vx - ex * t
        dy = vy - ey * t
        return dx * dx + dy * dy

    d2 = min(
        edge_dist2(e0x, e0y, v0x, v0y),
        edge_dist2(e1x, e1y, v1x, v1y),
        edge_dist2(e2x, e2y, v2x, v2y),
    )

    s = 1.0 if (e0x * e2y - e0y * e2x) >= 0.0 else -1.0
    c0 = s * (v0x * e0y - v0y * e0x)
    c1 = s * (v1x * e1y - v1y * e1x)
    c2 = s * (v2x * e2y - v2y * e2x)
    inside = min(c0, c1, c2) >= 0.0
    dist = math.sqrt(d2)
    return -dist if inside else dist


def sdf_right_arc(
    px: float,
    py: float,
    ox: float,
    oy: float,
    radius: float,
    half_angle_rad: float,
    half_thick: float,
) -> float:
    dx = px - ox
    dy = abs(py - oy)
    ca = math.cos(half_angle_rad)
    sa = math.sin(half_angle_rad)
    # Check whether point angle is within the arc span [-half_angle, +half_angle]
    if dx * sa >= dy * ca:
        # Closest point lies on the circular arc
        return abs(math.hypot(dx, dy) - radius) - half_thick
    # Closest point is the rounded cap endpoint at (radius * cos, radius * sin)
    return math.hypot(dx - radius * ca, dy - radius * sa) - half_thick


def sample_icon(u: float, v: float, size: int) -> tuple[float, float, float, float]:
    """Evaluate unmultiplied RGBA (0..255) at normalized coordinate (u, v) in [0, 1]."""
    pad = 0.0625
    half_ext = 0.5 - pad
    corner_r = 0.23
    border_w = max(1.35 / size, 0.046)

    d_box = sdf_rounded_box(u - 0.5, v - 0.5, half_ext, half_ext, corner_r)
    if d_box > 0.0:
        return (0.0, 0.0, 0.0, 0.0)

    # Outer cyan -> violet -> crimson glowing border ring
    if d_box >= -border_w:
        t = clamp((u * 0.65 + v * 0.55 - 0.08) / 1.04)
        if t < 0.52:
            r, g, b = lerp_rgb((6.0, 182.0, 212.0), (169.0, 112.0, 255.0), t / 0.52)
        else:
            r, g, b = lerp_rgb((169.0, 112.0, 255.0), (244.0, 63.0, 94.0), (t - 0.52) / 0.48)
        return (r, g, b, 255.0)

    # Deep obsidian-to-violet diagonal squircle background
    bg_t = clamp((u * 0.55 + v * 0.45))
    if bg_t < 0.5:
        rgb = lerp_rgb((14.0, 21.0, 38.0), (9.0, 11.0, 18.0), bg_t * 2.0)
    else:
        rgb = lerp_rgb((9.0, 11.0, 18.0), (25.0, 14.0, 44.0), (bg_t - 0.5) * 2.0)

    # Subtle ambient radial violet/cyan core glow behind the broadcast glyph
    glow_d = math.hypot(u - 0.48, v - 0.52)
    glow_a = clamp(1.0 - glow_d / 0.42) ** 2 * 0.24
    rgb = blend_over(rgb, (139.0, 92.0, 246.0), glow_a)

    # Live crimson beacon soft halo in upper-right
    dot_x, dot_y = 0.74, 0.235
    dot_r = max(1.55 / size, 0.058)
    d_dot = math.hypot(u - dot_x, v - dot_y) - dot_r
    if d_dot > 0.0 and d_dot < dot_r * 1.4:
        halo = (1.0 - d_dot / (dot_r * 1.4)) ** 2 * 0.45
        rgb = blend_over(rgb, (255.0, 59.0, 92.0), halo)

    # Broadcast play wedge (rounded triangle)
    tri_round = 0.032
    d_tri = sdf_triangle(u, v, 0.27, 0.33, 0.27, 0.75, 0.59, 0.54) - tri_round
    if d_tri <= 0.0:
        gt = clamp((u - 0.23) / 0.40 * 0.55 + (v - 0.30) / 0.48 * 0.45)
        tri_rgb = lerp_rgb((34.0, 211.0, 238.0), (192.0, 132.0, 252.0), gt)
        # Subtle inner luminance highlight
        inner_hl = clamp((-d_tri) / 0.11) * 0.22
        tri_rgb = blend_over(tri_rgb, (240.0, 248.0, 255.0), inner_hl)
        return (tri_rgb[0], tri_rgb[1], tri_rgb[2], 255.0)
    elif d_tri < 0.06:
        # Soft outer bloom around play wedge
        bloom = (1.0 - d_tri / 0.06) ** 2 * 0.28
        rgb = blend_over(rgb, (120.0, 170.0, 255.0), bloom)

    # Concentric broadcast signal arcs radiating rightward from play wedge
    arc_ox, arc_oy = 0.49, 0.54
    arc_span = math.radians(30.0)
    if size <= 16:
        d_arc = sdf_right_arc(u, v, arc_ox, arc_oy, 0.26, arc_span, max(0.75 / size, 0.032))
        if d_arc <= 0.0:
            return (34.0, 211.0, 238.0, 255.0)
    else:
        arc_ht = max(0.68 / size, 0.024)
        d_arc1 = sdf_right_arc(u, v, arc_ox, arc_oy, 0.21, arc_span, arc_ht)
        if d_arc1 <= 0.0:
            return (34.0, 211.0, 238.0, 255.0)
        elif d_arc1 < 0.045:
            rgb = blend_over(rgb, (34.0, 211.0, 238.0), (1.0 - d_arc1 / 0.045) ** 2 * 0.24)

        d_arc2 = sdf_right_arc(u, v, arc_ox, arc_oy, 0.305, arc_span, arc_ht)
        if d_arc2 <= 0.0:
            return (181.0, 123.0, 255.0, 255.0)
        elif d_arc2 < 0.045:
            rgb = blend_over(rgb, (169.0, 112.0, 255.0), (1.0 - d_arc2 / 0.045) ** 2 * 0.22)

    # Live "ON AIR" crimson beacon dot
    if d_dot <= 0.0:
        hl = clamp(1.0 - math.hypot(u - (dot_x - dot_r * 0.28), v - (dot_y - dot_r * 0.28)) / (dot_r * 0.9))
        dot_rgb = lerp_rgb((255.0, 59.0, 92.0), (255.0, 195.0, 208.0), hl * 0.45)
        return (dot_rgb[0], dot_rgb[1], dot_rgb[2], 255.0)

    return (rgb[0], rgb[1], rgb[2], 255.0)


def render_rgba(size: int, ss: int = 4) -> bytearray:
    """Render straight/unmultiplied top-down RGBA bytes using ss x ss supersampling."""
    pixels = bytearray(size * size * 4)
    inv_ss = 1.0 / ss
    inv_n = 1.0 / (ss * ss)
    offsets = [(i + 0.5) * inv_ss for i in range(ss)]

    for y in range(size):
        row_off = y * size * 4
        for x in range(size):
            acc_r = 0.0
            acc_g = 0.0
            acc_b = 0.0
            acc_a = 0.0
            for oy in offsets:
                v = (y + oy) / size
                for ox in offsets:
                    u = (x + ox) / size
                    r, g, b, a = sample_icon(u, v, size)
                    if a > 0.0:
                        w = a / 255.0
                        acc_r += r * w
                        acc_g += g * w
                        acc_b += b * w
                        acc_a += w
            idx = row_off + x * 4
            if acc_a > 0.0:
                out_a = clamp(acc_a * inv_n)
                pixels[idx] = int(round(clamp(acc_r / acc_a, 0.0, 255.0)))
                pixels[idx + 1] = int(round(clamp(acc_g / acc_a, 0.0, 255.0)))
                pixels[idx + 2] = int(round(clamp(acc_b / acc_a, 0.0, 255.0)))
                pixels[idx + 3] = int(round(out_a * 255.0))
    return pixels


def encode_png_rgba(width: int, height: int, pixels: bytearray) -> bytes:
    def chunk(ctype: bytes, data: bytes) -> bytes:
        c = ctype + data
        return struct.pack(">I", len(data)) + c + struct.pack(">I", zlib.crc32(c) & 0xFFFFFFFF)

    raw = bytearray()
    stride = width * 4
    for y in range(height):
        raw.append(0)
        raw.extend(pixels[y * stride : (y + 1) * stride])

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(bytes(raw), 9))
        + chunk(b"IEND", b"")
    )


def encode_ico_dib_bgra(size: int, pixels: bytearray) -> bytes:
    """Encode canonical 32-bit bottom-up BGRA BITMAPINFOHEADER DIB + 1-bit AND mask."""
    # BITMAPINFOHEADER: biHeight = size * 2 (XOR color mask + AND transparency mask)
    and_stride = ((size + 31) // 32) * 4
    xor_size = size * size * 4
    and_size = and_stride * size
    bih = struct.pack(
        "<IIIHHIIIIII",
        40,              # biSize
        size,            # biWidth
        size * 2,        # biHeight
        1,               # biPlanes
        32,              # biBitCount
        0,               # biCompression (BI_RGB)
        xor_size + and_size,
        0,
        0,
        0,
        0,
    )

    xor_buf = bytearray(xor_size)
    and_buf = bytearray(and_size)
    for y in range(size):
        src_y = size - 1 - y  # bottom-up scanlines
        src_row = src_y * size * 4
        dst_row = y * size * 4
        and_row = y * and_stride
        for x in range(size):
            si = src_row + x * 4
            di = dst_row + x * 4
            r, g, b, a = pixels[si], pixels[si + 1], pixels[si + 2], pixels[si + 3]
            xor_buf[di] = b
            xor_buf[di + 1] = g
            xor_buf[di + 2] = r
            xor_buf[di + 3] = a
            if a < 16:
                and_buf[and_row + (x >> 3)] |= 0x80 >> (x & 7)

    return bih + bytes(xor_buf) + bytes(and_buf)


def build_ico(frames: list[tuple[int, bytes]]) -> bytes:
    header = struct.pack("<HHH", 0, 1, len(frames))
    entries = bytearray()
    offset = 6 + 16 * len(frames)
    for size, data in frames:
        dim = 0 if size == 256 else size
        entries.extend(struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(data), offset))
        offset += len(data)
    return header + bytes(entries) + b"".join(data for _, data in frames)


def main() -> None:
    sizes = [16, 24, 32, 48, 64, 128, 256]
    ico_frames: list[tuple[int, bytes]] = []

    for size in sizes:
        rgba = render_rgba(size, ss=4)
        if size == 64:
            rgba_path = ASSETS_DIR / "icon_64.rgba"
            rgba_path.write_bytes(rgba)
            print(f"Wrote {rgba_path} ({len(rgba)} bytes)")
        if size == 256:
            png_256 = encode_png_rgba(size, size, rgba)
            png_path = ASSETS_DIR / "nulkast_256.png"
            png_path.write_bytes(png_256)
            print(f"Wrote {png_path} ({len(png_256)} bytes)")
            ico_frames.append((size, png_256))
        else:
            ico_frames.append((size, encode_ico_dib_bgra(size, rgba)))

    ico_bytes = build_ico(ico_frames)
    ico_path = ASSETS_DIR / "nulkast.ico"
    ico_path.write_bytes(ico_bytes)
    print(f"Wrote {ico_path} ({len(ico_bytes)} bytes, {len(sizes)} frames: {sizes})")

    rc_path = ASSETS_DIR / "nulkast.rc"
    rc_path.write_text('1 ICON "nulkast.ico"\n', encoding="utf-8")
    print(f"Wrote {rc_path}")


if __name__ == "__main__":
    main()
