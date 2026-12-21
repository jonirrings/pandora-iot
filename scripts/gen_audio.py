#!/usr/bin/env python3
"""生成实验 30 音乐播放 / 实验 31 录音机用的 WAV 测试资源。

输出均为 16-bit PCM, 44.1kHz, 双声道，无需第三方依赖。
"""
import array
import math
import os
import sys
import wave

OUT_DIR = "sdcard/AUDIO"
RATE = 44100
FADE_SEC = 0.010


def write_wav(path, left_fn, right_fn, seconds):
    n = int(RATE * seconds)
    samples = array.array("h")
    fade_samples = max(1, int(RATE * FADE_SEC))
    for i in range(n):
        t = i / RATE
        env = 1.0
        if i < fade_samples:
            env = i / fade_samples
        elif i >= n - fade_samples:
            env = (n - 1 - i) / fade_samples
        l = max(-1.0, min(1.0, left_fn(t) * env))
        r = max(-1.0, min(1.0, right_fn(t) * env))
        samples.append(int(round(l * 32767.0)))
        samples.append(int(round(r * 32767.0)))
    if sys.byteorder != "little":
        samples.byteswap()
    with wave.open(path, "wb") as w:
        w.setnchannels(2)
        w.setsampwidth(2)
        w.setframerate(RATE)
        w.writeframes(samples.tobytes())


def main():
    os.makedirs(OUT_DIR, exist_ok=True)

    # 1kHz 单音，左右声道相同，用于确认 I2S/ES8388 基本输出
    amp = 0.18
    write_wav(
        os.path.join(OUT_DIR, "TONE.WAV"),
        lambda t: amp * math.sin(2 * math.pi * 1000.0 * t),
        lambda t: amp * math.sin(2 * math.pi * 1000.0 * t),
        2.0,
    )

    # C 大调和弦 (C4/E4/G4)，左右声道相同但轻微相位差
    freqs = (261.63, 329.63, 392.00)
    chord_amp = 0.085
    write_wav(
        os.path.join(OUT_DIR, "CHORD.WAV"),
        lambda t: sum(chord_amp * math.sin(2 * math.pi * f * t) for f in freqs),
        lambda t: sum(chord_amp * math.sin(2 * math.pi * f * t + 0.30) for f in freqs),
        2.5,
    )

    # 左声道 440Hz / 右声道 660Hz，用于确认左右声道未接反
    write_wav(
        os.path.join(OUT_DIR, "STEREO.WAV"),
        lambda t: amp * math.sin(2 * math.pi * 440.0 * t),
        lambda t: amp * math.sin(2 * math.pi * 660.0 * t),
        2.0,
    )

    for name in ("TONE.WAV", "CHORD.WAV", "STEREO.WAV"):
        p = os.path.join(OUT_DIR, name)
        with wave.open(p, "rb") as w:
            print(
                f"{name}: {os.path.getsize(p)} bytes, {w.getnchannels()}ch "
                f"{w.getframerate()}Hz {w.getsampwidth() * 8}bit "
                f"{w.getnframes() / w.getframerate():.1f}s"
            )


if __name__ == "__main__":
    main()
