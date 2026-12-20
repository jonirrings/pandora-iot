#![allow(dead_code)]

//! ICM20608 六轴传感器驱动 (寄存器映射兼容 MPU6050 系)
//! 初始化序列对齐正点原子裸机例程实验20 的 icm20608.c (ICM20608_Init / icm_init):
//! 复位 -> 唤醒 -> ±2000dps / ±2g -> 50Hz 采样 -> 检查 WHO_AM_I(0xAF) -> PLL 时钟源

use crate::i2c_bitbang::BitI2c;

pub const MPU_ADDR: u8 = 0x68;

const MPU_SAMPLE_RATE_REG: u8 = 0x19;
const MPU_CFG_REG: u8 = 0x1A;
const MPU_GYRO_CFG_REG: u8 = 0x1B;
const MPU_ACCEL_CFG_REG: u8 = 0x1C;
const MPU_FIFO_EN_REG: u8 = 0x23;
const MPU_INTBP_CFG_REG: u8 = 0x37;
const MPU_INT_EN_REG: u8 = 0x38;
const MPU_ACCEL_XOUTH_REG: u8 = 0x3B;
const MPU_USER_CTRL_REG: u8 = 0x6A;
const MPU_PWR_MGMT1_REG: u8 = 0x6B;
const MPU_PWR_MGMT2_REG: u8 = 0x6C;
const MPU_DEVICE_ID_REG: u8 = 0x75;

pub struct Icm20608;

#[derive(Clone, Copy, defmt::Format)]
pub struct ImuData {
    pub accel_x: i16,
    pub accel_y: i16,
    pub accel_z: i16,
    pub temp_raw: i16,
    pub gyro_x: i16,
    pub gyro_y: i16,
    pub gyro_z: i16,
}

impl ImuData {
    /// 温度 (0.1°C): 25 + raw/326.8, 取 0.1 度精度
    pub fn temp_tenths_c(&self) -> i32 {
        250 + (self.temp_raw as i32 * 10) / 327
    }
}

impl Icm20608 {
    pub fn new() -> Self {
        Self
    }

    /// 按官方 ICM20608_Init 顺序初始化; 成功返回 true
    pub fn init(&mut self, i2c: &mut BitI2c) -> bool {
        i2c.select(0);
        // 复位器件, 等待 ~100ms (cortex_m::asm::delay 约 2 周期/次 -> 4M ≈ 100ms @80MHz)
        if !i2c.write_reg(MPU_ADDR, MPU_PWR_MGMT1_REG, 0x80) {
            return false;
        }
        cortex_m::asm::delay(4_000_000);

        // 唤醒
        if !i2c.write_reg(MPU_ADDR, MPU_PWR_MGMT1_REG, 0x00) {
            return false;
        }
        // 陀螺 ±2000dps, 加速度 ±2g
        i2c.write_reg(MPU_ADDR, MPU_GYRO_CFG_REG, 3 << 3);
        i2c.write_reg(MPU_ADDR, MPU_ACCEL_CFG_REG, 0x00);
        // 采样率 50Hz (分频 = 1000/50 - 1 = 19), LPF 25Hz (CFG=4)
        i2c.write_reg(MPU_ADDR, MPU_SAMPLE_RATE_REG, 19);
        i2c.write_reg(MPU_ADDR, MPU_CFG_REG, 4);
        // 关闭中断 / I2C 主机模式 / FIFO
        i2c.write_reg(MPU_ADDR, MPU_INT_EN_REG, 0x00);
        i2c.write_reg(MPU_ADDR, MPU_USER_CTRL_REG, 0x00);
        i2c.write_reg(MPU_ADDR, MPU_FIFO_EN_REG, 0x00);
        i2c.write_reg(MPU_ADDR, MPU_INTBP_CFG_REG, 0x80);
        i2c.write_reg(MPU_ADDR, 0x1D, 0x01);

        // 验证 WHO_AM_I: 本芯片读回 0xAE (官方 C 例程判 0xAF 但忽略了返回值, 两者都接受)
        match self.who_am_i(i2c) {
            Some(0xAE) | Some(0xAF) => {}
            _ => return false,
        }

        // 时钟源 PLL X 轴, 加速度与陀螺仪均工作, 再次设采样率
        i2c.write_reg(MPU_ADDR, MPU_PWR_MGMT1_REG, 0x01);
        i2c.write_reg(MPU_ADDR, MPU_PWR_MGMT2_REG, 0x00);
        i2c.write_reg(MPU_ADDR, MPU_SAMPLE_RATE_REG, 19);
        true
    }

    /// 读 WHO_AM_I (应为 0xAF)
    pub fn who_am_i(&mut self, i2c: &mut BitI2c) -> Option<u8> {
        i2c.select(0);
        i2c.read_reg(MPU_ADDR, MPU_DEVICE_ID_REG)
    }

    /// 连续读 14 字节: 加速度 XYZ + 温度 + 陀螺仪 XYZ
    pub fn read_all(&mut self, i2c: &mut BitI2c) -> Option<ImuData> {
        i2c.select(0);
        let mut buf = [0u8; 14];
        if !i2c.read_regs(MPU_ADDR, MPU_ACCEL_XOUTH_REG, &mut buf) {
            return None;
        }
        let rd = |i: usize| -> i16 { i16::from_be_bytes([buf[i], buf[i + 1]]) };
        Some(ImuData {
            accel_x: rd(0),
            accel_y: rd(2),
            accel_z: rd(4),
            temp_raw: rd(6),
            gyro_x: rd(8),
            gyro_y: rd(10),
            gyro_z: rd(12),
        })
    }
}
