import math
import struct
import zlib
from pathlib import Path

OUT_DIR = Path(r"C:\Users\joecr\Documents\Projects\EchoStreamTV_WindowsBuild\src-tauri\icons")
OUT_DIR.mkdir(parents=True, exist_ok=True)


def encode_png(width: int, height: int, rgba: bytes) -> bytes:
    def chunk(tag: bytes, data: bytes) -> bytes:
        return (
            struct.pack("!I", len(data))
            + tag
            + data
            + struct.pack("!I", zlib.crc32(tag + data) & 0xFFFFFFFF)
        )

    raw = bytearray()
    stride = width * 4
    for y in range(height):
        raw.append(0)
        raw.extend(rgba[y * stride : (y + 1) * stride])

    ihdr = struct.pack("!IIBBBBB", width, height, 8, 6, 0, 0, 0)
    idat = zlib.compress(bytes(raw), 9)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", idat) + chunk(b"IEND", b"")


def point_in_triangle(px: float, py: float, ax: float, ay: float, bx: float, by: float, cx: float, cy: float) -> bool:
    def sign(x1: float, y1: float, x2: float, y2: float, x3: float, y3: float) -> float:
        return (x1 - x3) * (y2 - y3) - (x2 - x3) * (y1 - y3)

    d1 = sign(px, py, ax, ay, bx, by)
    d2 = sign(px, py, bx, by, cx, cy)
    d3 = sign(px, py, cx, cy, ax, ay)
    has_neg = (d1 < 0) or (d2 < 0) or (d3 < 0)
    has_pos = (d1 > 0) or (d2 > 0) or (d3 > 0)
    return not (has_neg and has_pos)


def render_icon(size: int) -> bytes:
    buf = bytearray(size * size * 4)
    pad = size * 0.06
    rad = size * 0.20
    border = max(1.5, size * 0.04)

    # Play triangle coords
    cx = size * 0.53
    cy = size * 0.50
    r = size * 0.24
    ax, ay = cx - r * 0.65, cy - r * 0.85
    bx, by = cx + r * 0.95, cy
    tx, ty = cx - r * 0.65, cy + r * 0.85

    for y in range(size):
        for x in range(size):
            px, py = x + 0.5, y + 0.5
            # Signed distance to rounded rectangle
            qx = abs(px - size / 2.0) - (size / 2.0 - pad - rad)
            qy = abs(py - size / 2.0) - (size / 2.0 - pad - rad)
            dx = max(qx, 0.0)
            dy = max(qy, 0.0)
            dist = math.hypot(dx, dy) + min(max(qx, qy), 0.0) - rad

            idx = (y * size + x) * 4
            if dist > 0.5:
                continue

            # Inside rounded rect: dark obsidian background
            r_col, g_col, b_col, a_col = 7, 12, 22, 255
            if dist > -border:
                # Cyan/emerald border gradient
                t = x / max(1, size - 1)
                r_col = int(0 * (1 - t) + 16 * t)
                g_col = int(229 * (1 - t) + 245 * t)
                b_col = int(255 * (1 - t) + 160 * t)
            elif point_in_triangle(px, py, ax, ay, bx, by, tx, ty):
                r_col, g_col, b_col = 0, 229, 255

            if dist > -0.5:
                a_col = max(0, min(255, int(255 * (0.5 - dist))))

            buf[idx : idx + 4] = bytes((r_col, g_col, b_col, a_col))

    return bytes(buf)


def write_ico(path: Path, sizes: list[int]) -> None:
    pngs = [(s, encode_png(s, s, render_icon(s))) for s in sizes]
    header = struct.pack("<HHH", 0, 1, len(pngs))
    offset = 6 + 16 * len(pngs)
    entries = bytearray()
    body = bytearray()
    for s, data in pngs:
        w = 0 if s >= 256 else s
        entries.extend(struct.pack("<BBBBHHII", w, w, 0, 0, 1, 32, len(data), offset))
        body.extend(data)
        offset += len(data)
    path.write_bytes(header + bytes(entries) + bytes(body))


for sz, name in [(32, "32x32.png"), (128, "128x128.png"), (256, "128x128@2x.png"), (512, "icon.png")]:
    (OUT_DIR / name).write_bytes(encode_png(sz, sz, render_icon(sz)))

write_ico(OUT_DIR / "icon.ico", [16, 32, 48, 64, 128, 256])
print("Generated pure-Python PNG/ICO icons in", OUT_DIR)
