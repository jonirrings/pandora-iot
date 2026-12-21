#![allow(dead_code)]

//! 实验 22: NEC 红外发射 (板载红外发射头 PB0，低电平点亮/38kHz 载波)
//! 载波 38.46kHz (13us 低 + 13us 高)，时序与官方实验 22 一致，使用 TIM5 1MHz 计数器做微秒延时。
//! 提供 `irtx [key] [repeats]` 命令，可与板载红外接收头配合 (手挡反射) 做自发自收验证。

use core::sync::atomic::{AtomicU8, AtomicU32, Ordering};

use embassy_stm32::gpio::{Level, Output, Speed};
use embassy_stm32::peripherals::PB0;
use embassy_stm32::Peri;

use crate::pwm;

pub static IRTX_LAST_KEY: AtomicU8 = AtomicU8::new(0);
pub static IRTX_LAST_ADDR: AtomicU8 = AtomicU8::new(0);
pub static IRTX_COUNT: AtomicU32 = AtomicU32::new(0);

const HALF_PERIOD_US: u32 = 13; // 26us 周期 ≈ 38.46kHz
const MARK_BIT_US: u32 = 560;

pub struct IrTx {
    pin: Output<'static>,
}

impl IrTx {
    pub fn new(pin: Peri<'static, PB0>) -> Self {
        // 空闲高电平 = 红外发射管关闭
        Self {
            pin: Output::new(pin, Level::High, Speed::High),
        }
    }

    /// 基于 TIM5 1MHz 计数器的微秒延时 (TIM5 ARR=999，计数器 0..999 循环)
    fn delay_us(us: u32) {
        let mut remain = us;
        while remain > 0 {
            let chunk = remain.min(500);
            let start = pwm::tim5_us_now() % 1000;
            loop {
                let now = pwm::tim5_us_now() % 1000;
                let elapsed = if now >= start {
                    now - start
                } else {
                    1000 - start + now
                };
                if elapsed >= chunk {
                    break;
                }
            }
            remain -= chunk;
            crate::wwdg_pet();
        }
    }

    /// 38kHz 载波脉冲串，持续约 us 微秒 (低电平点亮红外管)
    fn mark(&mut self, us: u32) {
        let cycles = (us + 12) / 26;
        for i in 0..cycles {
            self.pin.set_low();
            Self::delay_us(HALF_PERIOD_US);
            self.pin.set_high();
            Self::delay_us(HALF_PERIOD_US);
            if i & 31 == 31 {
                crate::wwdg_pet();
            }
        }
        self.pin.set_high();
    }

    fn space(&mut self, us: u32) {
        self.pin.set_high();
        Self::delay_us(us);
    }

    /// 发送 NEC 帧；key 与现有接收端/官方键值一致 (例如 POWER=162)
    pub fn send_nec(&mut self, addr: u8, key: u8, repeats: u8) {
        let keyb = key.reverse_bits();
        let data = (((!keyb) as u32) << 24)
            | ((keyb as u32) << 16)
            | (((!addr) as u32 & 0xFF) << 8)
            | (addr as u32);
        // 9ms 引导 + 4.5ms 间隔
        self.mark(9000);
        self.space(4500);
        // 32 位数据，低位先发
        for i in 0..32 {
            self.mark(MARK_BIT_US);
            if (data >> i) & 1 == 0 {
                self.space(560);
            } else {
                self.space(1680);
            }
        }
        // 停止位 + 帧间隔
        self.mark(MARK_BIT_US);
        self.space(40_000);
        // 重复码 (可选)
        for _ in 0..repeats.min(4) {
            self.mark(9000);
            self.space(2250);
            self.mark(MARK_BIT_US);
            self.space(96_000);
        }
        self.pin.set_high();
        IRTX_LAST_KEY.store(key, Ordering::Relaxed);
        IRTX_LAST_ADDR.store(addr, Ordering::Relaxed);
        IRTX_COUNT.fetch_add(1, Ordering::Relaxed);
        defmt::info!(
            "IRTX: addr={} key={} repeats={} data={=u32:#x}",
            addr,
            key,
            repeats,
            data
        );
    }
}

pub fn last_key() -> u8 {
    IRTX_LAST_KEY.load(Ordering::Relaxed)
}

pub fn count() -> u32 {
    IRTX_COUNT.load(Ordering::Relaxed)
}
