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

def main():
    target = sys.argv[1] if len(sys.argv) > 1 else ROOT
    all_ok = True
    for name, fn in [("wifi_image_1.0.rbl", check_rbl), ("pandora.cfg", check_cfg)]:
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
