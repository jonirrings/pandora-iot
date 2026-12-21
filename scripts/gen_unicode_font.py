#!/usr/bin/env python3
"""从 TTF/TTC 生成 UTF-8/Unicode 索引的 16x16 点阵字库 (FONT16_U.BIN)。

默认覆盖 GBK (CP936) 双字节字符集，按 Unicode 码点建立 65536 项平坦索引表，
固件可用 UTF-8 字符串直接按 Unicode 查询字模。

依赖 Pillow: /usr/bin/python3 通常自带；如无请安装 python3-pil / Pillow。
"""
import argparse
import os
import struct
import zlib

try:
    from PIL import Image, ImageDraw, ImageFont
except ImportError as e:
    raise SystemExit("需要 Pillow (试 /usr/bin/python3 scripts/gen_unicode_font.py)") from e

WIDTH = 16
HEIGHT = 16
GLYPH_BYTES = WIDTH * HEIGHT // 8
INDEX_ENTRIES = 65536
INDEX_BYTES = INDEX_ENTRIES * 2
HEADER_SIZE = 32
MAGIC = b"PFNT"
MISSING = 0xFFFF
THRESHOLD = 96


def enumerate_gbk_codepoints():
    cps = set()
    for hi in range(0x81, 0xFF):
        for lo in range(0x40, 0xFF):
            if lo == 0x7F:
                continue
            try:
                s = bytes([hi, lo]).decode("gbk")
            except UnicodeDecodeError:
                continue
            if len(s) != 1:
                continue
            cp = ord(s)
            if cp <= 0xFFFF and not (0xE000 <= cp <= 0xF8FF):
                cps.add(cp)
    return sorted(cps)


def render_glyph(draw, font, ch):
    im = Image.new("L", (WIDTH, HEIGHT), 0)
    d = ImageDraw.Draw(im)
    d.text((WIDTH // 2, HEIGHT // 2), ch, font=font, fill=255, anchor="mm")
    bw = im.point(lambda p: 255 if p >= THRESHOLD else 0)
    # 16x16: each row 2 bytes, MSB at left
    out = bytearray(GLYPH_BYTES)
    for y in range(HEIGHT):
        row = 0
        for x in range(WIDTH):
            if bw.getpixel((x, y)) > 0:
                row |= 1 << (15 - x)
        out[y * 2] = (row >> 8) & 0xFF
        out[y * 2 + 1] = row & 0xFF
    return bytes(out)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--font", default="/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc")
    ap.add_argument("--index", type=int, default=2, help="TTC face index; Noto Sans CJK SC = 2")
    ap.add_argument("--size", type=int, default=16)
    ap.add_argument("--output", default="sdcard/SYSTEM/FONT/FONT16_U.BIN")
    args = ap.parse_args()

    if args.size != WIDTH:
        raise SystemExit("当前格式固定 16x16")
    font = ImageFont.truetype(args.font, args.size, index=args.index)
    cps = enumerate_gbk_codepoints()
    print(f"font={args.font} index={args.index} chars={len(cps)}")

    index = [MISSING] * INDEX_ENTRIES
    glyphs = bytearray()
    dummy_draw = ImageDraw.Draw(Image.new("L", (WIDTH, HEIGHT), 0))
    count = 0
    for cp in cps:
        ch = chr(cp)
        g = render_glyph(dummy_draw, font, ch)
        index[cp] = count
        glyphs.extend(g)
        count += 1
    print(f"glyphs={count} glyph_data={len(glyphs)} total={HEADER_SIZE + INDEX_BYTES + len(glyphs)}")

    index_bytes = bytearray(INDEX_BYTES)
    for cp, gid in enumerate(index):
        struct.pack_into("<H", index_bytes, cp * 2, gid)

    payload = bytes(index_bytes) + bytes(glyphs)
    payload_crc = zlib.crc32(payload) & 0xFFFFFFFF
    glyph_offset = HEADER_SIZE + INDEX_BYTES
    header = struct.pack(
        "<4sHBBHHIIIII",
        MAGIC,
        1,
        WIDTH,
        HEIGHT,
        GLYPH_BYTES,
        2,
        count,
        HEADER_SIZE,
        glyph_offset,
        payload_crc,
        0,
    )
    assert len(header) == HEADER_SIZE, len(header)
    os.makedirs(os.path.dirname(args.output), exist_ok=True)
    with open(args.output, "wb") as f:
        f.write(header)
        f.write(payload)
    print(f"wrote {args.output} ({os.path.getsize(args.output)} bytes, crc32=0x{payload_crc:08X})")


if __name__ == "__main__":
    main()
