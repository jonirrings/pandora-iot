#![allow(dead_code)]

//! USART1 中断接收环形缓冲 (USMART 风格串口命令行输入)
//! ISR 每收到一个字节立即存入环形缓冲，主循环再按行解析，避免 50ms 轮询丢字节。

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicUsize, Ordering};

use embassy_stm32::pac::USART1;

const RX_SIZE: usize = 256;
const RX_MASK: usize = RX_SIZE - 1;

struct RxBuf(UnsafeCell<[u8; RX_SIZE]>);
unsafe impl Sync for RxBuf {}
static RX_DATA: RxBuf = RxBuf(UnsafeCell::new([0u8; RX_SIZE]));
static RX_HEAD: AtomicUsize = AtomicUsize::new(0);
static RX_TAIL: AtomicUsize = AtomicUsize::new(0);

/// 开启 USART1 RXNE 中断并清空软件环形缓冲
pub fn init() {
    RX_HEAD.store(0, Ordering::Relaxed);
    RX_TAIL.store(0, Ordering::Relaxed);
    let r = USART1;
    r.cr1().modify(|w| {
        w.set_rxneie(true);
    });
    r.cr3().modify(|w| {
        w.set_eie(true);
    });
    unsafe {
        cortex_m::peripheral::NVIC::unmask(embassy_stm32::pac::Interrupt::USART1);
    }
}

/// USART1 中断处理入口 (由 main.rs 的 Handler 调用)
pub unsafe fn on_irq() {
    let r = USART1;
    let isr = r.isr().read();
    if isr.pe() || isr.fe() || isr.ne() || isr.ore() {
        r.icr().write(|w| {
            w.set_pe(true);
            w.set_fe(true);
            w.set_ne(true);
            w.set_ore(true);
        });
    }
    if isr.rxne() {
        let b = unsafe { (r.rdr().as_ptr() as *const u8).read_volatile() };
        let head = RX_HEAD.load(Ordering::Relaxed);
        let next = (head + 1) & RX_MASK;
        if next != RX_TAIL.load(Ordering::Acquire) {
            unsafe {
                (*RX_DATA.0.get())[head] = b;
            }
            RX_HEAD.store(next, Ordering::Release);
        }
    }
}

pub fn poll_byte() -> Option<u8> {
    let tail = RX_TAIL.load(Ordering::Relaxed);
    if tail == RX_HEAD.load(Ordering::Acquire) {
        return None;
    }
    let b = unsafe { (*RX_DATA.0.get())[tail] };
    RX_TAIL.store((tail + 1) & RX_MASK, Ordering::Release);
    Some(b)
}
