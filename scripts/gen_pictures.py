#!/usr/bin/env python3
"""生成图片显示实验示例资源 (BMP 24-bit / JPEG 240x240)。"""
import os
from PIL import Image, ImageDraw, ImageFont

OUT_DIR = "sdcard/PICTURE"
W = H = 240
FONT_CJK = "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc"
FONT_BOLD = "/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc"
FONT_EN = "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf"


def make_background(top=(16, 32, 64), bottom=(28, 78, 110)):
    im = Image.new("RGB", (W, H))
    px = im.load()
    for y in range(H):
        t = y / (H - 1)
        c = tuple(int(top[i] * (1 - t) + bottom[i] * t) for i in range(3))
        for x in range(W):
            px[x, y] = c
    return im


def make_pandora_bmp(path):
    im = make_background((12, 28, 56), (22, 66, 98))
    d = ImageDraw.Draw(im)
    # decorative circles
    d.ellipse((150, -40, 290, 100), outline=(38, 100, 140), width=3)
    d.ellipse((-60, 130, 110, 300), outline=(30, 82, 120), width=3)

    f_title = ImageFont.truetype(FONT_EN, 23)
    f_cn = ImageFont.truetype(FONT_CJK, 21, index=2)
    f_small = ImageFont.truetype(FONT_EN, 12)
    d.text((16, 22), "Pandora IoT", font=f_title, fill=(245, 250, 255))
    d.text((16, 58), "STM32L475VE", font=f_small, fill=(110, 220, 255))
    d.text((16, 92), "正点原子 潘多拉", font=f_cn, fill=(255, 224, 80))
    d.text((16, 126), "BMP 240x240", font=f_small, fill=(190, 220, 240))
    d.text((16, 146), "UTF-8 中文显示测试", font=ImageFont.truetype(FONT_CJK, 16, index=2), fill=(140, 235, 180))

    # RGB565 color bars
    colors = [
        (255, 255, 255), (255, 255, 0), (0, 255, 255), (0, 255, 0),
        (255, 0, 255), (255, 0, 0), (0, 0, 255), (0, 0, 0),
    ]
    bw = W // len(colors)
    for i, c in enumerate(colors):
        d.rectangle((i * bw, 184, (i + 1) * bw - 1, 215), fill=c)
    # gray ramp
    for x in range(W):
        v = x * 255 // (W - 1)
        d.line((x, 216, x, 239), fill=(v, v, v))
    im.save(path)


def make_pandora_jpg(path):
    im = make_background((38, 22, 58), (96, 46, 86))
    d = ImageDraw.Draw(im)
    for i, r in enumerate([92, 72, 52]):
        col = (180 - i * 30, 90 + i * 35, 160 - i * 20)
        d.ellipse((120 - r, 100 - r, 120 + r, 100 + r), outline=col, width=4)
    d.polygon([(120, 28), (150, 82), (210, 90), (164, 126), (178, 184), (120, 152), (62, 184), (76, 126), (30, 90), (90, 82)], outline=(255, 210, 90))
    f_title = ImageFont.truetype(FONT_EN, 22)
    f_cn = ImageFont.truetype(FONT_CJK, 20, index=2)
    f_small = ImageFont.truetype(FONT_EN, 11)
    d.text((14, 190), "JPEG 240x240", font=f_small, fill=(225, 230, 245))
    d.text((112, 188), "图片显示", font=f_cn, fill=(255, 240, 150))
    d.text((14, 213), "Pandora L475", font=ImageFont.truetype(FONT_EN, 21), fill=(245, 245, 255))
    im.save(path, "JPEG", quality=92, optimize=True)


def make_color_bars_bmp(path):
    im = Image.new("RGB", (W, H), (0, 0, 0))
    d = ImageDraw.Draw(im)
    colors = [
        (255, 255, 255), (255, 255, 0), (0, 255, 255), (0, 255, 0),
        (255, 0, 255), (255, 0, 0), (0, 0, 255), (0, 0, 0),
    ]
    bw = W // len(colors)
    for i, c in enumerate(colors):
        d.rectangle((i * bw, 0, (i + 1) * bw - 1, 150), fill=c)
    for x in range(W):
        v = x * 255 // (W - 1)
        d.line((x, 151, x, 205), fill=(v, v, v))
    for y in range(206, H):
        for x in range(W):
            r = (x >> 3) & 0x1F
            g = (y >> 2) & 0x3F
            b = ((x + y) >> 3) & 0x1F
            d.point((x, y), fill=(r << 3, g << 2, b << 3))
    f = ImageFont.truetype(FONT_EN, 13)
    d.rectangle((48, 62, 192, 92), fill=(0, 0, 0))
    d.text((56, 68), "COLOR TEST 240x240", font=f, fill=(255, 255, 255))
    im.save(path)


def main():
    os.makedirs(OUT_DIR, exist_ok=True)
    make_pandora_bmp(os.path.join(OUT_DIR, "PANDORA.BMP"))
    make_pandora_jpg(os.path.join(OUT_DIR, "PANDORA.JPG"))
    make_color_bars_bmp(os.path.join(OUT_DIR, "COLOR_BARS.BMP"))
    for name in ["PANDORA.BMP", "PANDORA.JPG", "COLOR_BARS.BMP"]:
        p = os.path.join(OUT_DIR, name)
        print(name, os.path.getsize(p), "bytes")


if __name__ == "__main__":
    main()
