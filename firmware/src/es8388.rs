#![allow(dead_code)]

//! ES8388 立体声音频 Codec 驱动 (I2C 地址 0x10，与 AP3216C/ICM20608 共用 PC0/PC1)
//! 寄存器初始化与播放/录音模式序列对齐正点原子 Pandora 裸机例程。

use crate::i2c_bitbang::BitI2c;

pub const ADDR: u8 = 0x10;

fn delay_ms(ms: u32) {
    cortex_m::asm::delay(80_000u32.saturating_mul(ms));
}

fn wr(i2c: &mut BitI2c, reg: u8, val: u8, ok: &mut bool) {
    if !i2c.write_reg(ADDR, reg, val) {
        *ok = false;
    }
}

/// 上电后初始化 ES8388 (调用前需先通过 PA15 打开音频电源并等待稳定)
pub fn init(i2c: &mut BitI2c) -> bool {
    i2c.select(0);
    let mut ok = true;
    wr(i2c, 0x00, 0x80, &mut ok);
    delay_ms(10);
    wr(i2c, 0x00, 0x00, &mut ok);
    delay_ms(100);
    wr(i2c, 0x01, 0x58, &mut ok);
    wr(i2c, 0x01, 0x50, &mut ok);
    wr(i2c, 0x02, 0xF3, &mut ok);
    wr(i2c, 0x02, 0xF0, &mut ok);
    wr(i2c, 0x03, 0x09, &mut ok);
    wr(i2c, 0x00, 0x06, &mut ok);
    wr(i2c, 0x04, 0x00, &mut ok);
    wr(i2c, 0x08, 0x00, &mut ok);
    wr(i2c, 0x2B, 0x80, &mut ok);
    wr(i2c, 0x09, 0x88, &mut ok); // ADC L/R PGA +24dB (板载 MIC)
    wr(i2c, 0x0C, 0x4C, &mut ok); // ADC I2S 16-bit
    wr(i2c, 0x0D, 0x02, &mut ok); // ADC MCLK/fs = 256
    wr(i2c, 0x10, 0x00, &mut ok);
    wr(i2c, 0x11, 0x00, &mut ok);
    wr(i2c, 0x17, 0x18, &mut ok); // DAC I2S 16-bit
    wr(i2c, 0x18, 0x02, &mut ok); // DAC MCLK/fs = 256
    wr(i2c, 0x1A, 0x00, &mut ok);
    wr(i2c, 0x1B, 0x00, &mut ok);
    wr(i2c, 0x27, 0xB8, &mut ok); // L 混音: DAC -> 输出
    wr(i2c, 0x2A, 0xB8, &mut ok); // R 混音: DAC -> 输出
    delay_ms(100);
    ok
}

/// 设置耳机输出音量 (0..=33, 0=-30dB, 30=0dB, 33=+3dB)
pub fn set_volume(i2c: &mut BitI2c, vol: u8) -> bool {
    i2c.select(0);
    let v = vol.min(33);
    let mut ok = true;
    wr(i2c, 0x2E, v, &mut ok);
    wr(i2c, 0x2F, v, &mut ok);
    wr(i2c, 0x30, v, &mut ok);
    wr(i2c, 0x31, v, &mut ok);
    ok
}

/// 播放模式: 开启 DAC、关闭 ADC，DAC 走输出通道 1 (耳机)
pub fn configure_playback(i2c: &mut BitI2c, vol: u8) -> bool {
    i2c.select(0);
    let mut ok = true;
    wr(i2c, 0x02, 0x0A, &mut ok); // ES8388_ADDA_Cfg(0, 1)
    wr(i2c, 0x04, 0x30, &mut ok); // ES8388_Output_Cfg(1): OUT1
    wr(i2c, 0x17, 0x18, &mut ok); // 16-bit I2S
    wr(i2c, 0x27, 0xB8, &mut ok);
    wr(i2c, 0x2A, 0xB8, &mut ok);
    let _ = set_volume(i2c, vol);
    ok
}

/// 录音模式: 开启 ADC、关闭 DAC，选择输入通道 1 (板载 MIC)，输出通道 2 关闭
pub fn configure_record(i2c: &mut BitI2c) -> bool {
    i2c.select(0);
    let mut ok = true;
    wr(i2c, 0x02, 0x05, &mut ok); // ADC on / DAC off
    wr(i2c, 0x03, 0x00, &mut ok); // ADC L/R、输入、MIC 偏置、biasgen 全部 normal
    wr(i2c, 0x04, 0x0C, &mut ok); // DAC 关闭, 输出通道 2 (不监听)
    // 板载 MIC 为差分输入 (MIC_P -> LIN1, MIC_N -> RIN1)：
    // LINSEL=11, RINSEL=11, DSSEL=0, DSR=0 选择 LIN1-RIN1 差分
    wr(i2c, 0x0A, 0xF0, &mut ok);
    wr(i2c, 0x0B, 0x02, &mut ok); // DS=0 (LIN1-RIN1), ASDOUT 正常输出
    wr(i2c, 0x0C, 0x0C, &mut ok); // ADC: I2S, 16-bit, 左右声道各自输出
    wr(i2c, 0x0D, 0x02, &mut ok); // 256 fs
    wr(i2c, 0x0F, 0x00, &mut ok); // ADC 取消静音
    wr(i2c, 0x10, 0x00, &mut ok); // LADC 数字音量 0dB
    wr(i2c, 0x11, 0x00, &mut ok); // RADC 数字音量 0dB
    wr(i2c, 0x17, 0x18, &mut ok); // DAC 16-bit I2S (保持)
    ok
}

pub fn read_reg(i2c: &mut BitI2c, reg: u8) -> Option<u8> {
    i2c.select(0);
    i2c.read_reg(ADDR, reg)
}
