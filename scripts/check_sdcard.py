#!/usr/bin/env python3
"""检查要拷贝到 TF 卡根目录的配置文件与 AP6181 固件镜像。"""
import os
import struct
import sys
import zlib

ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "sdcard")

def check_rbl(path):
    data = open(path, "rb").read()
    ok = True
    if len(data) != 212608:
        print(f"  ! size={len(data)}, expected 212608")
        ok = False
    if data[:4] != b"RBL\x00":
        print("  ! bad magic (expected RBL\\0)")
        ok = False
    if len(data) >= 96:
        crc_calc = zlib.crc32(data[:92]) & 0xFFFFFFFF
        crc_hdr = struct.unpack_from("<I", data, 92)[0]
        raw_size = struct.unpack_from("<I", data, 84)[0]
        fw_size = struct.unpack_from("<I", data, 88)[0]
        if crc_calc != crc_hdr:
            print(f"  ! header crc mismatch calc={crc_calc:#x} hdr={crc_hdr:#x}")
            ok = False
        if raw_size != 212500 or fw_size != 212512:
            print(f"  ! unexpected sizes raw={raw_size} fw={fw_size}")
            ok = False
        print(f"  RBL ok={ok} raw_size={raw_size} fw_size={fw_size} hdr_crc={crc_hdr:#x}")
    return ok

def check_cfg(path):
    needed = {"wifi_ssid", "wifi_pass", "server_port"}
    seen = {}
    for ln, line in enumerate(open(path, encoding="utf-8"), 1):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        if "=" not in line:
            print(f"  ! line {ln}: missing '='")
            return False
        k, v = line.split("=", 1)
        k = k.strip()
        v = v.strip()
        if k in seen and seen[k] != v:
            print(f"  ! line {ln}: duplicate key {k}")
            return False
        seen[k] = v
    missing = needed - set(seen)
    if missing:
        print(f"  ! missing keys: {sorted(missing)}")
        return False
    host = seen.get("server_host", seen.get("server_ip"))
    if not host:
        print("  ! missing keys: ['server_host' or 'server_ip']")
        return False
    if any(c.isspace() for c in host):
        print(f"  ! invalid host: {host!r}")
        return False
    port = int(seen["server_port"])
    if not (1 <= port <= 65535):
        print(f"  ! invalid server_port {port}")
        return False
    dns = seen.get("dns_server", "")
    print(f"  cfg ok: ssid={seen['wifi_ssid']} server={host}:{port}" + (f" dns={dns}" if dns else ""))
    return True

def check_font(path):
    data = open(path, "rb").read()
    ok = True
    if len(data) < 32 or data[:4] != b"PFNT":
        print("  ! bad PFNT magic/size")
        return False
    version, width, height, glyph_bytes, index_bytes, glyph_count, index_off, glyph_off, crc, _ = struct.unpack_from("<HBBHHIIIII", data, 4)
    if version != 1 or width != 16 or height != 16 or glyph_bytes != 32 or index_bytes != 2:
        print(f"  ! unexpected header version={version} {width}x{height} glyph={glyph_bytes} index={index_bytes}")
        ok = False
    if index_off != 32 or glyph_off != 32 + 65536 * 2:
        print(f"  ! unexpected offsets index={index_off} glyph={glyph_off}")
        ok = False
    expect = glyph_off + glyph_count * glyph_bytes
    if len(data) != expect:
        print(f"  ! size={len(data)} expected={expect}")
        ok = False
    calc = zlib.crc32(data[index_off:]) & 0xFFFFFFFF
    if calc != crc:
        print(f"  ! crc mismatch calc={calc:#x} hdr={crc:#x}")
        ok = False
    if len(data) >= index_off + 0x6C49 * 2 + 2:
        gid = struct.unpack_from("<H", data, index_off + 0x6C49 * 2)[0]
        if gid != 0xFFFF and glyph_off + gid * glyph_bytes + glyph_bytes <= len(data):
            print(f"  font ok={ok} glyphs={glyph_count} crc={crc:#x} '汉' gid={gid}")
        else:
            print("  ! '汉' glyph missing")
            ok = False
    return ok

def check_picture(path):
    data = open(path, "rb").read()
    if path.upper().endswith(".BMP"):
        if len(data) < 54 or data[:2] != b"BM":
            print("  ! bad BMP header")
            return False
        w, h = struct.unpack_from("<ii", data, 18)
        bpp = struct.unpack_from("<H", data, 28)[0]
        ok = w == 240 and h == 240 and bpp == 24
        print(f"  BMP ok={ok} size={w}x{h} bpp={bpp} bytes={len(data)}")
        return ok
    if path.upper().endswith(".JPG"):
        ok = data[:2] == b"\xff\xd8"
        print(f"  JPG ok={ok} bytes={len(data)}")
        return ok
    return True

def check_wav(path):
    data = open(path, "rb").read()
    ok = (
        len(data) >= 44
        and data[:4] == b"RIFF"
        and data[8:12] == b"WAVE"
        and data[12:16] == b"fmt "
        and data[36:40] == b"data"
    )
    if not ok:
        print("  ! bad WAV header")
        return False
    fmt, channels, rate, byte_rate, block_align, bits = struct.unpack_from(
        "<HHIIHH", data, 20
    )
    data_len = struct.unpack_from("<I", data, 40)[0]
    ok = (
        fmt == 1
        and channels == 2
        and rate == 44100
        and bits == 16
        and block_align == 4
        and byte_rate == rate * block_align
        and data_len + 44 == len(data)
    )
    print(
        f"  WAV ok={ok} {channels}ch {rate}Hz {bits}bit "
        f"frames={data_len // block_align} bytes={len(data)}"
    )
    return ok

def main():
    target = sys.argv[1] if len(sys.argv) > 1 else ROOT
    all_ok = True
    checks = [
        ("wifi_image_1.0.rbl", check_rbl),
        ("pandora.cfg", check_cfg),
        ("SYSTEM/FONT/FONT16_U.BIN", check_font),
        ("PICTURE/COLOR_BARS.BMP", check_picture),
        ("PICTURE/PANDORA.BMP", check_picture),
        ("PICTURE/PANDORA.JPG", check_picture),
        ("AUDIO/TONE.WAV", check_wav),
        ("AUDIO/CHORD.WAV", check_wav),
        ("AUDIO/STEREO.WAV", check_wav),
    ]
    for name, fn in checks:
        p = os.path.join(target, name)
        print(f"== {p}")
        if not os.path.isfile(p):
            print("  ! missing")
            all_ok = False
            continue
        if not fn(p):
            all_ok = False
    print("RESULT:", "OK" if all_ok else "FAILED")
    return 0 if all_ok else 1

if __name__ == "__main__":
    # 允许: python3 check_sdcard.py            # 检查仓库 sdcard/ 目录
    #       python3 check_sdcard.py /media/xx # 检查已挂载的 TF 卡
    sys.exit(main())
