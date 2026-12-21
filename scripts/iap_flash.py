#!/usr/bin/env python3
"""USART1 串口 IAP 固件升级脚本

用法:
    python3 scripts/iap_flash.py --port /dev/ttyUSB0 --bin target/thumbv7em-none-eabihf/release/pandora-firmware

流程:
    1. 先运行本脚本并保持串口打开
    2. 按下开发板复位键或重新上电；脚本会持续发送 0x55 同步字节
    3. Bootloader 进入 IAP 后，脚本按帧发送固件并校验 CRC32
"""
import argparse
import os
import select
import struct
import subprocess
import sys
import tempfile
import termios
import time
import zlib

SYNC = b"\x55"
MAGIC = b"\xA5\x5A"
ACK = 0x06
NAK = 0x15
CMD_PING = 0x01
CMD_START = 0x02
CMD_DATA = 0x03
CMD_END = 0x04
MAX_CHUNK = 232  # 8 字节对齐；加 4 字节 offset 后 236 <= bootloader 240 字节上限
APP_MAX_SIZE = 448 * 1024


def crc16_ccitt(data: bytes) -> int:
    crc = 0xFFFF
    for b in data:
        crc ^= b << 8
        for _ in range(8):
            if crc & 0x8000:
                crc = ((crc << 1) ^ 0x1021) & 0xFFFF
            else:
                crc = (crc << 1) & 0xFFFF
    return crc


def open_serial(path: str, baud: int) -> int:
    fd = os.open(path, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
    attrs = termios.tcgetattr(fd)
    iflag, oflag, cflag, lflag = attrs[0], attrs[1], attrs[2], attrs[3]
    iflag &= ~(
        termios.IGNBRK
        | termios.BRKINT
        | termios.PARMRK
        | termios.ISTRIP
        | termios.INLCR
        | termios.IGNCR
        | termios.ICRNL
        | termios.IXON
    )
    oflag &= ~termios.OPOST
    lflag &= ~(termios.ECHO | termios.ECHONL | termios.ICANON | termios.ISIG | termios.IEXTEN)
    cflag &= ~(termios.CSIZE | termios.PARENB | termios.CSTOPB)
    if hasattr(termios, "CRTSCTS"):
        cflag &= ~termios.CRTSCTS
    cflag |= termios.CS8 | termios.CREAD | termios.CLOCAL
    speed = getattr(termios, f"B{baud}")
    attrs[0], attrs[1], attrs[2], attrs[3] = iflag, oflag, cflag, lflag
    attrs[4] = attrs[5] = speed
    attrs[6][termios.VMIN] = 0
    attrs[6][termios.VTIME] = 0
    termios.tcsetattr(fd, termios.TCSANOW, attrs)
    termios.tcflush(fd, termios.TCIOFLUSH)
    return fd


def write_all(fd: int, data: bytes) -> None:
    view = memoryview(data)
    while view:
        try:
            n = os.write(fd, view)
            view = view[n:]
        except BlockingIOError:
            time.sleep(0.001)


def read_some(fd: int, timeout: float) -> bytes:
    r, _, _ = select.select([fd], [], [], timeout)
    if not r:
        return b""
    try:
        return os.read(fd, 4096)
    except BlockingIOError:
        return b""


def read_exact(fd: int, n: int, timeout: float) -> bytes:
    end = time.monotonic() + timeout
    buf = bytearray()
    while len(buf) < n:
        remain = end - time.monotonic()
        if remain <= 0:
            raise TimeoutError(f"等待 {n} 字节超时，已收到 {bytes(buf)!r}")
        buf.extend(read_some(fd, remain))
    return bytes(buf)


def make_frame(cmd: int, payload: bytes = b"") -> bytes:
    if len(payload) > 240:
        raise ValueError("payload too large")
    head = bytes([cmd, len(payload) & 0xFF, (len(payload) >> 8) & 0xFF])
    body = head + payload
    crc = crc16_ccitt(body)
    return MAGIC + body + struct.pack("<H", crc)


def send_cmd(fd: int, cmd: int, payload: bytes = b"", timeout: float = 2.0, retries: int = 3) -> None:
    frame = make_frame(cmd, payload)
    last_err = None
    for attempt in range(retries):
        write_all(fd, frame)
        try:
            b = read_exact(fd, 1, timeout)[0]
        except TimeoutError as e:
            last_err = e
            continue
        if b == ACK:
            return
        if b != NAK:
            raise RuntimeError(f"意外响应字节 0x{b:02X}")
        last_err = RuntimeError("Bootloader 返回 NAK")
        time.sleep(0.05)
    raise RuntimeError(f"命令 0x{cmd:02X} 失败: {last_err}")


def main() -> int:
    ap = argparse.ArgumentParser(description="Pandora STM32L475 USART1 IAP 升级")
    ap.add_argument("--port", default="/dev/ttyUSB0", help="串口设备，例如 /dev/ttyUSB0 或 /dev/ttyACM0")
    ap.add_argument("--bin", required=True, help="应用固件 ELF 或 bin (ELF 会自动用 objcopy 提取可加载段)")
    ap.add_argument("--baud", type=int, default=115200)
    ap.add_argument("--enter-timeout", type=float, default=15.0, help="等待进入 Bootloader 的超时秒数")
    args = ap.parse_args()

    raw = open(args.bin, "rb").read()
    if raw[:4] == b"\x7fELF":
        tmp = tempfile.NamedTemporaryFile(prefix="pandora_iap_", suffix=".bin", delete=False)
        tmp_path = tmp.name
        tmp.close()
        try:
            subprocess.run(
                ["arm-none-eabi-objcopy", "-O", "binary", args.bin, tmp_path],
                check=True,
            )
            data = open(tmp_path, "rb").read()
            print(f"已从 ELF 提取固件: {tmp_path} ({len(data)} 字节)")
        finally:
            try:
                os.unlink(tmp_path)
            except OSError:
                pass
    else:
        data = raw
    if not data or len(data) > APP_MAX_SIZE:
        print(f"固件大小无效: {len(data)} 字节")
        return 2
    crc = zlib.crc32(data) & 0xFFFFFFFF
    padded_len = len(data) + ((8 - len(data) % 8) % 8)
    print(f"固件: {len(data)} 字节, padded={padded_len}, CRC32=0x{crc:08X}")

    try:
        fd = open_serial(args.port, args.baud)
    except OSError as e:
        print(f"打开串口 {args.port} 失败: {e}")
        return 2

    try:
        print("请复位或重新上电开发板，正在等待 Bootloader ...")
        start = time.monotonic()
        acc = bytearray()
        last_sync = 0.0
        entered = False
        while time.monotonic() - start < args.enter_timeout:
            now = time.monotonic()
            if now - last_sync > 0.05:
                write_all(fd, SYNC)
                last_sync = now
            acc.extend(read_some(fd, 0.05))
            if b"IAP,ready" in acc:
                entered = True
                break
        if not entered:
            print(f"等待进入 Bootloader 超时 (收到: {bytes(acc[-120:])!r})")
            return 1
        termios.tcflush(fd, termios.TCIFLUSH)
        print("Bootloader 已进入 IAP 模式")

        send_cmd(fd, CMD_PING, b"", timeout=2.0)
        print("PING OK")

        # START: total_size + crc32
        payload = struct.pack("<II", len(data), crc)
        send_cmd(fd, CMD_START, payload, timeout=30.0, retries=2)
        print("擦除完成，开始写入...")

        sent = 0
        last_pct = -1
        for offset in range(0, len(data), MAX_CHUNK):
            chunk = data[offset : offset + MAX_CHUNK]
            pad = (-len(chunk)) % 8
            chunk_padded = chunk + b"\xFF" * pad
            payload = struct.pack("<I", offset) + chunk_padded
            send_cmd(fd, CMD_DATA, payload, timeout=3.0)
            sent += len(chunk_padded)
            pct = (min(offset + len(chunk), len(data)) * 100) // len(data)
            if pct >= last_pct + 10 or pct == 100:
                print(f"  写入 {pct:3d}% ({min(offset + len(chunk), len(data))}/{len(data)})")
                last_pct = pct

        send_cmd(fd, CMD_END, b"", timeout=5.0, retries=1)
        print("校验通过，Bootloader 已跳转应用")
        # 读取几行启动日志便于确认
        time.sleep(0.4)
        tail = b""
        while True:
            part = read_some(fd, 0.2)
            if not part:
                break
            tail += part
        if tail:
            print(tail.decode("utf-8", "replace").strip())
        return 0
    except Exception as e:
        print(f"升级失败: {e}")
        return 1
    finally:
        os.close(fd)


if __name__ == "__main__":
    sys.exit(main())
