#![allow(dead_code)]

//! 实验 17: DMA 串口发送 (USART1_TX 使用 DMA1_Channel4，请求号 2，与官方例程一致)
//! 存储器 -> 外设模式，8 位数据宽度，存储器地址递增；传输前通过 USART1 CR3.DMAT 使能
//! DMA 发送请求，完成后等待 DMA TCIF 与 USART TC，恢复普通阻塞发送。
//! 注意: STM32L4 的 DMA 控制器不支持存储器到存储器模式，因此使用官方例程的 USART1 TX DMA。

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use embassy_stm32::pac::bdma::vals::{Dir, Pl, Size};
use embassy_stm32::pac::{DMA1, USART1};
use embassy_time::Instant;

pub const MAX_BYTES: usize = 256;
const USART1_TDR_ADDR: u32 = 0x4001_3828;
/// DMA1 channel index for DMA1_Channel4 (0-based) and USART1_TX request C4S=2
const DMA_CH: usize = 3;
const USART1_TX_REQ: u8 = 2;

struct Buf(UnsafeCell<[u8; MAX_BYTES]>);
unsafe impl Sync for Buf {}
static TX_BUF: Buf = Buf(UnsafeCell::new([0u8; MAX_BYTES]));

pub static DMA_LAST_BYTES: AtomicU32 = AtomicU32::new(0);
pub static DMA_LAST_US: AtomicU32 = AtomicU32::new(0);
pub static DMA_LAST_OK: AtomicBool = AtomicBool::new(false);

pub struct DmaTester;

impl DmaTester {
    pub fn new() -> Self {
        Self
    }

    /// 通过 DMA1_CH4 向 USART1 发送 bytes (1..=256) 字节，返回 (成功, 耗时 us)
    pub fn run(&mut self, bytes: usize) -> (bool, u32) {
        let n = bytes.clamp(1, MAX_BYTES);
        // 填充可读测试文本: 重复 "PANDORA-DMA-TX " 并以 CRLF 结尾
        let buf = unsafe { &mut *TX_BUF.0.get() };
        const PAT: &[u8] = b"PANDORA STM32L475 DMA USART1 TX TEST ";
        for i in 0..n {
            buf[i] = PAT[i % PAT.len()];
        }
        if n >= 2 {
            buf[n - 2] = b'\r';
            buf[n - 1] = b'\n';
        }

        let usart = USART1;
        let dma = DMA1;
        let ch = dma.ch(DMA_CH);

        // 停止并清理通道
        ch.cr().modify(|w| w.set_en(false));
        while ch.cr().read().en() {}
        dma.ifcr().write(|w| {
            w.set_gif(DMA_CH, true);
            w.set_tcif(DMA_CH, true);
            w.set_htif(DMA_CH, true);
            w.set_teif(DMA_CH, true);
        });

        // 等待此前阻塞发送完成
        let mut guard = 0u32;
        while !usart.isr().read().tc() && guard < 100_000 {
            guard += 1;
        }

        // 配置 DMA1_Channel4: USART1_TX (C4S=2), 内存 -> 外设, 8-bit, 内存递增
        dma.cselr().modify(|w| w.set_cs(DMA_CH, USART1_TX_REQ));
        ch.par().write_value(USART1_TDR_ADDR);
        ch.mar().write_value(buf.as_ptr() as u32);
        ch.ndtr().write(|w| w.set_ndt(n as u16));
        usart.cr3().modify(|w| w.set_dmat(true));
        ch.cr().write(|w| {
            w.set_dir(Dir::FROM_MEMORY);
            w.set_pinc(false);
            w.set_minc(true);
            w.set_psize(Size::BITS8);
            w.set_msize(Size::BITS8);
            w.set_pl(Pl::HIGH);
            w.set_tcie(false);
            w.set_htie(false);
            w.set_teie(false);
            w.set_en(true);
        });

        let t0 = Instant::now();
        let mut ok = false;
        let mut loops = 0u32;
        // 等待 DMA 传输完成 (256B @115200 约 22ms)
        while loops < 500_000 {
            if dma.isr().read().tcif(DMA_CH) {
                ok = true;
                break;
            }
            loops += 1;
            if loops & 0x3FF == 0 {
                crate::wwdg_pet();
            }
        }
        // 等待 USART 移位寄存器发送完成
        let mut guard = 0u32;
        while !usart.isr().read().tc() && guard < 500_000 {
            guard += 1;
        }
        let us = t0.elapsed().as_micros() as u32;

        usart.cr3().modify(|w| w.set_dmat(false));
        ch.cr().modify(|w| w.set_en(false));
        while ch.cr().read().en() {}
        dma.ifcr().write(|w| {
            w.set_gif(DMA_CH, true);
            w.set_tcif(DMA_CH, true);
            w.set_htif(DMA_CH, true);
            w.set_teif(DMA_CH, true);
        });
        if loops >= 500_000 {
            ok = false;
        }

        DMA_LAST_BYTES.store(n as u32, Ordering::Relaxed);
        DMA_LAST_US.store(us, Ordering::Relaxed);
        DMA_LAST_OK.store(ok, Ordering::Relaxed);
        (ok, us)
    }
}

pub fn last_bytes() -> u32 {
    DMA_LAST_BYTES.load(Ordering::Relaxed)
}

pub fn last_us() -> u32 {
    DMA_LAST_US.load(Ordering::Relaxed)
}

pub fn last_ok() -> bool {
    DMA_LAST_OK.load(Ordering::Relaxed)
}
