#![allow(dead_code)]

//! AHT10 温湿度传感器 (I2C 地址 0x38, SCL=PD6, SDA=PC1)

use crate::i2c_bitbang::BitI2c;

const ADDR: u8 = 0x38;
const CMD_NORMAL: u8 = 0xA8;
const CMD_CALIBRATE: u8 = 0xE1;
const CMD_MEASURE: u8 = 0xAC;

pub struct Aht10;

impl Aht10 {
    pub fn new() -> Self {
        Self
    }

    /// 初始化/校准 (对齐官方 AHT10_Init 流程)
    pub fn init(&mut self, i2c: &mut BitI2c) -> bool {
        i2c.select(1);
        if !i2c.write_bytes(ADDR, &[CMD_NORMAL, 0x00, 0x00]) {
            return false;
        }
        cortex_m::asm::delay(12_000_000); // ~300ms
        if !i2c.write_bytes(ADDR, &[CMD_CALIBRATE, 0x08, 0x00]) {
            return false;
        }
        cortex_m::asm::delay(12_000_000); // ~300ms
        true
    }

    /// 触发一次测量 (之后约 80ms 再调用 read)
    pub fn trigger(&mut self, i2c: &mut BitI2c) -> bool {
        i2c.select(1);
        i2c.write_bytes(ADDR, &[CMD_MEASURE, 0x33, 0x00])
    }

    /// 读取测量结果: (温度 0.1°C, 湿度 0.1%)
    pub fn read(&mut self, i2c: &mut BitI2c) -> Option<(i32, u32)> {
        i2c.select(1);
        let mut b = [0u8; 6];
        if !i2c.read_bytes(ADDR, &mut b) {
            return None;
        }
        if b[0] & 0x80 != 0 {
            // busy
            return None;
        }
        let hum_raw = ((b[1] as u32) << 12) | ((b[2] as u32) << 4) | ((b[3] as u32) >> 4);
        let temp_raw = (((b[3] & 0x0F) as u32) << 16) | ((b[4] as u32) << 8) | (b[5] as u32);
        let hum_tenths = (hum_raw * 1000) / (1 << 20);
        let temp_tenths = (temp_raw as i32 * 2000) / (1 << 20) - 500;
        Some((temp_tenths, hum_tenths))
    }
}
