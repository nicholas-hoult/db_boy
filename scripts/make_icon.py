"""生成 App 图标：深色圆角底 + 三层琥珀色数据库圆柱（品牌色见 crates/palette）。纯标准库写 PNG。

用法：python3 make_icon.py <输出.iconset 目录>
"""
import os
import struct
import sys
import zlib

BG = (14, 17, 20)          # palette::DARK.bg
AMBER = (240, 160, 48)     # palette::DARK.accent
AMBER_TOP = (255, 205, 120)
GAP = (14, 17, 20)


def round_rect(x, y, x0, y0, w, h, r):
    cx = min(max(x, x0 + r), x0 + w - r)
    cy = min(max(y, y0 + r), y0 + h - r)
    return (x - cx) ** 2 + (y - cy) ** 2 <= r * r


def ellipse(x, y, cx, cy, rx, ry):
    return ((x - cx) / rx) ** 2 + ((y - cy) / ry) ** 2 <= 1.0


RX, RY, BODY = 0.25, 0.07, 0.115
TIERS = [0.27, 0.45, 0.63]  # 每层顶部椭圆中心的 y（相对徽标）


def tier_hit(u, v, yt, grow):
    rx, ry = RX + grow, RY + grow
    in_body = (0.5 - rx) <= u <= (0.5 + rx) and (yt) <= v <= (yt + BODY)
    return in_body or ellipse(u, v, 0.5, yt, rx, ry) or ellipse(u, v, 0.5, yt + BODY, rx, ry)


def shade(u, v):
    """徽标内部坐标 (0..1) → 颜色"""
    col = BG
    for yt in TIERS:  # 自上而下：下一层的顶部椭圆盖住上一层的下沿，用深色描边分层
        if tier_hit(u, v, yt, 0.012):
            col = GAP
        if tier_hit(u, v, yt, 0.0):
            col = AMBER_TOP if ellipse(u, v, 0.5, yt, RX, RY) else AMBER
    return col


def render(n):
    m = n * 0.1
    bw = n - 2 * m
    rows = []
    ss = 2  # 2x2 超采样抗锯齿
    for y in range(n):
        row = bytearray([0])
        for x in range(n):
            acc = [0, 0, 0, 0]
            for sy in range(ss):
                for sx in range(ss):
                    fx, fy = x + (sx + .5) / ss, y + (sy + .5) / ss
                    if round_rect(fx, fy, m, m, bw, bw, bw * 0.22):
                        c = shade((fx - m) / bw, (fy - m) / bw)
                        acc[0] += c[0]; acc[1] += c[1]; acc[2] += c[2]; acc[3] += 255
            k = ss * ss
            a = acc[3] // k
            if a:
                cnt = acc[3] // 255
                row += bytes((acc[0] // cnt, acc[1] // cnt, acc[2] // cnt, a))
            else:
                row += bytes((0, 0, 0, 0))
        rows.append(bytes(row))
    raw = b"".join(rows)

    def chunk(t, d):
        return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xFFFFFFFF)

    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", n, n, 8, 6, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b"")


out = sys.argv[1]
os.makedirs(out, exist_ok=True)
for s in (16, 32, 128, 256, 512):
    open(f"{out}/icon_{s}x{s}.png", "wb").write(render(s))
    open(f"{out}/icon_{s}x{s}@2x.png", "wb").write(render(s * 2))
