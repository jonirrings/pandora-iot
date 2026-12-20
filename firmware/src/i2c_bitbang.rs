#![allow(dead_code)]

//! 软件模拟 I2C (bit-bang): PC0=SCL, PC1=SDA
//! 时序与操作序列对齐正点原子裸机例程实验20 的 myiic.c:
//! 半周期约 2us (80MHz 下 asm::delay(80))，SDA 在输入/输出间按官方流程切换。

use embassy_stm32::gpio::{Flex, Pin, Pull, Speed};
use embassy_stm32::Peri;

/// 约 2us 延时: asm::delay(n) 每次循环约 2 个周期, 80MHz 下 delay(80) ≈ 2us
#[inline(always)]
fn delay() {
    cortex_m::asm::delay(80);
}

pub struct BitI2c {
    scl: Flex<'static>,
    sda: Flex<'static>,
}

impl BitI2c {
    /// 对应 myiic.c 的 IIC_Init: PC0/PC1 推挽输出, 初始均拉高
    pub fn new(scl: Peri<'static, impl Pin>, sda: Peri<'static, impl Pin>) -> Self {
        let mut scl = Flex::new(scl);
        let mut sda = Flex::new(sda);
        scl.set_as_output(Speed::High);
        sda.set_as_output(Speed::High);
        scl.set_high();
        sda.set_high();
        Self { scl, sda }
    }

    /// START: SCL 高时 SDA 由高到低
    pub fn start(&mut self) {
        self.sda.set_as_output(Speed::High);
        self.sda.set_high();
        self.scl.set_high();
        delay();
        self.sda.set_low();
        delay();
        self.scl.set_low();
    }

    /// STOP: SCL 高时 SDA 由低到高
    pub fn stop(&mut self) {
        self.sda.set_as_output(Speed::High);
        self.sda.set_low();
        self.scl.set_high();
        delay();
        self.sda.set_high();
        delay();
        self.scl.set_low();
    }

    /// 等待从机 ACK (对应 IIC_Wait_Ack). 返回 true 表示收到 ACK (SDA 低)
    pub fn wait_ack(&mut self) -> bool {
        self.sda.set_as_input(Pull::Up);
        delay();
        self.scl.set_high();
        delay();
        let mut err = 0;
        while self.sda.is_high() {
            err += 1;
            if err > 250 {
                self.stop();
                return false;
            }
        }
        self.scl.set_low();
        true
    }

    /// 发送一个字节 (对应 IIC_Send_Byte), 不处理 ACK
    pub fn write_byte(&mut self, byte: u8) {
        self.sda.set_as_output(Speed::High);
        self.scl.set_low();
        let mut txd = byte;
        for _ in 0..8 {
            if txd & 0x80 != 0 {
                self.sda.set_high();
            } else {
                self.sda.set_low();
            }
            txd <<= 1;
            self.scl.set_high();
            delay();
            self.scl.set_low();
            delay();
        }
    }

    fn send_ack(&mut self, ack: bool) {
        self.scl.set_low();
        self.sda.set_as_output(Speed::High);
        if ack {
            self.sda.set_low();
        } else {
            self.sda.set_high();
        }
        delay();
        self.scl.set_high();
        delay();
        self.scl.set_low();
    }

    /// 读一个字节 (对应 IIC_Read_Byte), ack=true 回 ACK, false 回 NACK
    pub fn read_byte(&mut self, ack: bool) -> u8 {
        self.sda.set_as_input(Pull::Up);
        let mut receive = 0u8;
        for _ in 0..8 {
            self.scl.set_low();
            delay();
            self.scl.set_high();
            receive <<= 1;
            if self.sda.is_high() {
                receive |= 1;
            }
            delay();
        }
        self.send_ack(ack);
        receive
    }

    /// 写单字节寄存器 (对应 MPU_Write_Byte / MPU_Write_Len)
    pub fn write_reg(&mut self, addr: u8, reg: u8, val: u8) -> bool {
        self.start();
        self.write_byte(addr << 1);
        if !self.wait_ack() {
            self.stop();
            return false;
        }
        self.write_byte(reg);
        if !self.wait_ack() {
            self.stop();
            return false;
        }
        self.write_byte(val);
        let ok = self.wait_ack();
        self.stop();
        ok
    }

    /// 连续读多个寄存器 (对应 MPU_Read_Len)
    pub fn read_regs(&mut self, addr: u8, reg: u8, buf: &mut [u8]) -> bool {
        self.start();
        self.write_byte(addr << 1);
        if !self.wait_ack() {
            self.stop();
            return false;
        }
        self.write_byte(reg);
        self.wait_ack(); // 官方此处不检查返回值
        self.start();
        self.write_byte((addr << 1) | 1);
        self.wait_ack();
        let n = buf.len();
        for (i, b) in buf.iter_mut().enumerate() {
            *b = self.read_byte(i != n - 1); // 最后一个字节回 NACK
        }
        self.stop();
        true
    }

    /// 读单字节寄存器
    pub fn read_reg(&mut self, addr: u8, reg: u8) -> Option<u8> {
        let mut buf = [0u8; 1];
        if self.read_regs(addr, reg, &mut buf) {
            Some(buf[0])
        } else {
            None
        }
    }
}
