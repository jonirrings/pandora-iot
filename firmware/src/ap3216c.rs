#![allow(dead_code)]

//! AP3216C 光环境传感器 (I2C 0x1E, SCL=PC0, SDA=PC1)

use crate::i2c_bitbang::BitI2c;

const ADDR: u8 = 0x1E;

#[derive(Clone, Copy, defmt::Format)]
pub struct ApData {
    pub ir: u16,
    pub ps: u16,
    pub als: u16,
}

pub struct Ap3216c;

impl Ap3216c {
    pub fn new() -> Self {
        Self
    }

    pub fn init(&mut self, i2c: &mut BitI2c) -> bool {
        i2c.select(0);
        if !i2c.write_reg(ADDR, 0x00, 0x04) {
            return false;
        }
        cortex_m::asm::delay(2_000_000); // ~50ms
        if !i2c.write_reg(ADDR, 0x00, 0x03) {
            return false;
        }
        cortex_m::asm::delay(5_000_000); // ~120ms (数据更新周期 112.5ms)
        i2c.read_reg(ADDR, 0x00) == Some(0x03)
    }

    pub fn read(&mut self, i2c: &mut BitI2c) -> Option<ApData> {
        i2c.select(0);
        // 按官方例程逐字节读 0x0A..0x0F (AP3216C 不依赖连续读自增)
        let mut b = [0u8; 6];
        for (i, v) in b.iter_mut().enumerate() {
            *v = i2c.read_reg(ADDR, 0x0A + i as u8)?;
        }
        let ir = if b[0] & 0x80 != 0 {
            0
        } else {
            ((b[1] as u16) << 2) | ((b[0] & 0x03) as u16)
        };
        let als = ((b[3] as u16) << 8) | (b[2] as u16);
        let ps = if b[4] & 0x40 != 0 {
            0
        } else {
            (((b[5] & 0x3F) as u16) << 4) | ((b[4] & 0x0F) as u16)
        };
        Some(ApData { ir, ps, als })
    }
}
