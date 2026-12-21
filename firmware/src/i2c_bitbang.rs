#![allow(dead_code)]

//! 软件模拟 I2C (bit-bang): 支持两条 SCL + 共享 SDA
//! 总线 0: SCL=PC0, SDA=PC1  (ICM20608 @0x68, AP3216C @0x1E)
//! 总线 1: SCL=PD6, SDA=PC1  (AHT10 @0x38)
//! 时序与操作序列对齐正点原子裸机例程 myiic.c: 半周期约 2us。

use embassy_stm32::Peri;
use embassy_stm32::gpio::{Flex, Pin, Pull, Speed};

#[inline(always)]
fn delay() {
    cortex_m::asm::delay(80);
}

pub struct BitI2c {
    scl0: Flex<'static>,
    scl1: Option<Flex<'static>>,
    sda: Flex<'static>,
    active: u8,
}

impl BitI2c {
    pub fn new(scl: Peri<'static, impl Pin>, sda: Peri<'static, impl Pin>) -> Self {
        let mut scl0 = Flex::new(scl);
        let mut sda = Flex::new(sda);
        scl0.set_as_output(Speed::High);
        sda.set_as_output(Speed::High);
        scl0.set_high();
        sda.set_high();
        Self {
            scl0,
            scl1: None,
            sda,
            active: 0,
        }
    }

    pub fn new_dual(
        scl0: Peri<'static, impl Pin>,
        scl1: Peri<'static, impl Pin>,
        sda: Peri<'static, impl Pin>,
    ) -> Self {
        let mut scl0 = Flex::new(scl0);
        let mut scl1 = Flex::new(scl1);
        let mut sda = Flex::new(sda);
        scl0.set_as_output(Speed::High);
        scl1.set_as_output(Speed::High);
        sda.set_as_output(Speed::High);
        scl0.set_high();
        scl1.set_high();
        sda.set_high();
        Self {
            scl0,
            scl1: Some(scl1),
            sda,
            active: 0,
        }
    }

    /// 选择 SCL 线: 0=PC0 (ICM20608/AP3216C), 1=PD6 (AHT10)
    pub fn select(&mut self, line: u8) {
        if line != self.active {
            self.scl_high();
            self.active = line;
            self.scl_high();
        }
    }

    fn scl_high(&mut self) {
        if self.active == 0 {
            self.scl0.set_high();
        } else if let Some(s) = self.scl1.as_mut() {
            s.set_high();
        }
    }

    fn scl_low(&mut self) {
        if self.active == 0 {
            self.scl0.set_low();
        } else if let Some(s) = self.scl1.as_mut() {
            s.set_low();
        }
    }

    /// START: SCL 高时 SDA 由高到低
    pub fn start(&mut self) {
        self.sda.set_as_output(Speed::High);
        self.sda.set_high();
        self.scl_high();
        delay();
        self.sda.set_low();
        delay();
        self.scl_low();
    }

    /// STOP: SCL 高时 SDA 由低到高, 结束后总线空闲 (SCL/SDA 均高)
    pub fn stop(&mut self) {
        self.sda.set_as_output(Speed::High);
        self.sda.set_low();
        self.scl_high();
        delay();
        self.sda.set_high();
        delay();
        self.scl_high();
    }

    /// 等待从机 ACK, true 表示收到 ACK
    pub fn wait_ack(&mut self) -> bool {
        self.sda.set_as_input(Pull::Up);
        delay();
        self.scl_high();
        delay();
        let mut err = 0;
        while self.sda.is_high() {
            err += 1;
            if err > 250 {
                self.stop();
                return false;
            }
        }
        self.scl_low();
        true
    }

    /// 发送一个字节 (不含 ACK)
    pub fn write_byte(&mut self, byte: u8) {
        self.sda.set_as_output(Speed::High);
        self.scl_low();
        let mut txd = byte;
        for _ in 0..8 {
            if txd & 0x80 != 0 {
                self.sda.set_high();
            } else {
                self.sda.set_low();
            }
            txd <<= 1;
            self.scl_high();
            delay();
            self.scl_low();
            delay();
        }
    }

    fn send_ack(&mut self, ack: bool) {
        self.scl_low();
        self.sda.set_as_output(Speed::High);
        if ack {
            self.sda.set_low();
        } else {
            self.sda.set_high();
        }
        delay();
        self.scl_high();
        delay();
        self.scl_low();
    }

    /// 读一个字节, ack=true 回 ACK, false 回 NACK
    pub fn read_byte(&mut self, ack: bool) -> u8 {
        self.sda.set_as_input(Pull::Up);
        let mut receive = 0u8;
        for _ in 0..8 {
            self.scl_low();
            delay();
            self.scl_high();
            receive <<= 1;
            if self.sda.is_high() {
                receive |= 1;
            }
            delay();
        }
        self.send_ack(ack);
        receive
    }

    /// 写单字节寄存器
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

    /// 连续读写数据字节 (无寄存器地址), 供 AHT10 命令/读取使用
    pub fn write_bytes(&mut self, addr: u8, data: &[u8]) -> bool {
        self.start();
        self.write_byte(addr << 1);
        if !self.wait_ack() {
            self.stop();
            return false;
        }
        let mut ok = true;
        for &b in data {
            self.write_byte(b);
            if !self.wait_ack() {
                ok = false;
                break;
            }
        }
        self.stop();
        ok
    }

    pub fn read_bytes(&mut self, addr: u8, buf: &mut [u8]) -> bool {
        self.start();
        self.write_byte((addr << 1) | 1);
        if !self.wait_ack() {
            self.stop();
            return false;
        }
        let n = buf.len();
        for (i, b) in buf.iter_mut().enumerate() {
            *b = self.read_byte(i != n - 1);
        }
        self.stop();
        true
    }

    /// 连续读多个寄存器
    pub fn read_regs(&mut self, addr: u8, reg: u8, buf: &mut [u8]) -> bool {
        self.start();
        self.write_byte(addr << 1);
        if !self.wait_ack() {
            self.stop();
            return false;
        }
        self.write_byte(reg);
        self.wait_ack();
        self.start();
        self.write_byte((addr << 1) | 1);
        self.wait_ack();
        let n = buf.len();
        for (i, b) in buf.iter_mut().enumerate() {
            *b = self.read_byte(i != n - 1);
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
