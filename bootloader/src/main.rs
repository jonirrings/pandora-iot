#![no_std]
#![no_main]

//! STM32L475 串口 IAP Bootloader
//! 占用 Flash 0x08000000..0x0800FFFF (64KB)，应用位于 0x08010000 (448KB)
//! USART1: PA9=TX, PA10=RX, 115200 8N1
//!
//! 协议:
//!   同步字节 0x55 -> Bootloader 回复 "IAP,ready\r\n"
//!   帧格式: [0xA5, 0x5A, cmd, len_lo, len_hi, payload..., crc16_lo, crc16_hi]
//!   CRC16-CCITT (poly 0x1021, init 0xFFFF) 覆盖 cmd + len + payload
//!   命令:
//!     0x01 PING   payload 空 -> ACK
//!     0x02 START  payload 8B: total_size(u32 LE) + crc32(u32 LE) -> 擦除并 ACK
//!     0x03 DATA   payload: offset(u32 LE) + data (len-4 为 8 的倍数) -> ACK
//!     0x04 END    payload 空 -> 校验 CRC/向量表后 ACK 并跳转应用
//!   ACK=0x06, NAK=0x15

use core::sync::atomic::{Ordering, compiler_fence};

use cortex_m::peripheral::syst::SystClkSource;
use embassy_stm32::flash::{Blocking as FlashBlocking, Flash};
use embassy_stm32::gpio::Pull;
use embassy_stm32::mode::Blocking;
use embassy_stm32::rcc::{
    Config as RccConfig, Hse, HseMode, Pll, PllMul, PllPreDiv, PllQDiv, PllRDiv, PllSource, Sysclk,
};
use embassy_stm32::time::Hertz;
use embassy_stm32::usart::{Config as UartConfig, Uart};

use defmt_rtt as _;
use panic_probe as _;

#[defmt::panic_handler]
fn defmt_panic() -> ! {
    panic_probe::hard_fault()
}

const APP_BASE: u32 = 0x0801_0000;
const FLASH_BASE: u32 = 0x0800_0000;
const APP_OFFSET: u32 = APP_BASE - FLASH_BASE;
const APP_MAX_SIZE: usize = 446 * 1024; // 末尾 2KB (0x0807F800) 保留给应用内部 Flash EEPROM
const PAGE_SIZE: u32 = 2048;
const SYNC_BYTE: u8 = 0x55;
const MAGIC0: u8 = 0xA5;
const MAGIC1: u8 = 0x5A;
const ACK: u8 = 0x06;
const NAK: u8 = 0x15;
const CMD_PING: u8 = 0x01;
const CMD_START: u8 = 0x02;
const CMD_DATA: u8 = 0x03;
const CMD_END: u8 = 0x04;
const BOOT_WAIT_MS: u32 = 500;
const MAX_PAYLOAD: usize = 240;

struct SysTickMs<'a> {
    syst: &'a mut cortex_m::peripheral::SYST,
}

impl<'a> SysTickMs<'a> {
    fn new(syst: &'a mut cortex_m::peripheral::SYST) -> Self {
        syst.set_clock_source(SystClkSource::Core);
        syst.set_reload(79_999); // 80MHz -> 1ms
        syst.clear_current();
        syst.enable_counter();
        Self { syst }
    }

    fn wait_ms(&mut self, ms: u32) {
        for _ in 0..ms {
            while !self.syst.has_wrapped() {}
        }
    }
}

fn rx_poll() -> Option<u8> {
    let u = embassy_stm32::pac::USART1;
    let isr = u.isr().read();
    if isr.rxne() {
        Some(u.rdr().read().dr() as u8)
    } else {
        None
    }
}

fn rx_byte() -> u8 {
    loop {
        if let Some(b) = rx_poll() {
            return b;
        }
    }
}

fn tx_bytes(uart: &mut Uart<'_, Blocking>, data: &[u8]) {
    let _ = uart.blocking_write(data);
    let _ = uart.blocking_flush();
}

fn crc16_update(mut crc: u16, data: &[u8]) -> u16 {
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            if crc & 0x8000 != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

fn app_is_valid() -> bool {
    unsafe {
        let sp = core::ptr::read_volatile(APP_BASE as *const u32);
        let rv = core::ptr::read_volatile((APP_BASE + 4) as *const u32);
        sp >= 0x2000_0000
            && sp <= 0x2001_8000
            && (sp & 7) == 0
            && (rv & 1) == 1
            && rv >= APP_BASE
            && rv < APP_BASE + APP_MAX_SIZE as u32
    }
}

fn jump_to_app() -> ! {
    cortex_m::peripheral::NVIC::mask(embassy_stm32::pac::Interrupt::USART1);
    let mut cp = unsafe { cortex_m::Peripherals::steal() };
    cp.SYST.disable_counter();
    cp.SYST.disable_interrupt();
    compiler_fence(Ordering::SeqCst);
    unsafe { cortex_m::interrupt::enable() };
    unsafe { cortex_m::asm::bootload(APP_BASE as *const u32) }
}

fn send_ack(uart: &mut Uart<'_, Blocking>, ok: bool) {
    tx_bytes(uart, &[if ok { ACK } else { NAK }]);
}

/// 读取一帧到 payload，返回 (cmd, len)。帧错误时返回 None，由调用方回 NAK。
fn read_frame(payload: &mut [u8]) -> Option<(u8, usize)> {
    loop {
        let b = rx_byte();
        if b != MAGIC0 {
            continue;
        }
        let b2 = rx_byte();
        if b2 != MAGIC1 {
            continue;
        }
        let cmd = rx_byte();
        let lo = rx_byte() as usize;
        let hi = rx_byte() as usize;
        let len = lo | (hi << 8);
        if len > MAX_PAYLOAD || len > payload.len() {
            defmt::error!("IAP: bad len {}", len as u16);
            return None;
        }
        let mut crc = 0xFFFFu16;
        crc = crc16_update(crc, &[cmd, lo as u8, hi as u8]);
        for i in 0..len {
            let x = rx_byte();
            payload[i] = x;
            crc = crc16_update(crc, &[x]);
        }
        let clo = rx_byte() as u16;
        let chi = rx_byte() as u16;
        let got = clo | (chi << 8);
        if got != crc {
            defmt::warn!("IAP: crc16 mismatch got={:04x} calc={:04x}", got, crc);
            return None;
        }
        return Some((cmd, len));
    }
}

fn handle_iap(uart: &mut Uart<'_, Blocking>, flash: &mut Flash<'_, FlashBlocking>) -> ! {
    let mut total_size: usize = 0;
    let mut total_crc: u32 = 0;
    let mut written: usize = 0;
    let mut running_crc: u32 = 0xFFFF_FFFF;
    let mut payload = [0u8; MAX_PAYLOAD];

    loop {
        let Some((cmd, len)) = read_frame(&mut payload) else {
            send_ack(uart, false);
            continue;
        };
        match cmd {
            CMD_PING => {
                send_ack(uart, true);
            }
            CMD_START => {
                if len != 8 {
                    send_ack(uart, false);
                    continue;
                }
                let size =
                    u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
                let crc = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
                if size == 0 || size > APP_MAX_SIZE {
                    defmt::error!("IAP: bad size {}", size as u32);
                    send_ack(uart, false);
                    continue;
                }
                let aligned = ((size as u32 + PAGE_SIZE - 1) / PAGE_SIZE) * PAGE_SIZE;
                defmt::info!("IAP: erase {} bytes @ {:08x}", aligned, APP_BASE);
                let erase_ok = flash
                    .blocking_erase(APP_OFFSET, APP_OFFSET + aligned)
                    .is_ok();
                if !erase_ok {
                    defmt::error!("IAP: erase failed");
                    send_ack(uart, false);
                    continue;
                }
                total_size = size;
                total_crc = crc;
                written = 0;
                running_crc = 0xFFFF_FFFF;
                defmt::info!("IAP: start size={} crc={:08x}", size as u32, crc);
                send_ack(uart, true);
            }
            CMD_DATA => {
                if len < 12 || (len - 4) % 8 != 0 {
                    send_ack(uart, false);
                    continue;
                }
                let offset =
                    u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
                let data = &payload[4..len];
                if offset != written || offset >= total_size || offset + data.len() > total_size + 7
                {
                    send_ack(uart, false);
                    continue;
                }
                let remaining = total_size.saturating_sub(offset);
                let actual = data.len().min(remaining);
                running_crc = crc32_update(running_crc, &data[..actual]);
                let write_ok = flash
                    .blocking_write(APP_OFFSET + offset as u32, data)
                    .is_ok();
                if !write_ok {
                    defmt::error!("IAP: write failed @ {}", offset as u32);
                    send_ack(uart, false);
                    continue;
                }
                written = offset + data.len();
                send_ack(uart, true);
            }
            CMD_END => {
                let calc_crc = !running_crc;
                let aligned_size = (total_size + 7) / 8 * 8;
                let size_ok = total_size > 0 && written >= total_size && written <= aligned_size;
                let crc_ok = calc_crc == total_crc;
                let vec_ok = app_is_valid();
                defmt::info!(
                    "IAP: end written={} size={} crc={:08x}/{:08x} vec={}",
                    written as u32,
                    total_size as u32,
                    calc_crc,
                    total_crc,
                    vec_ok
                );
                if size_ok && crc_ok && vec_ok {
                    send_ack(uart, true);
                    // 留出 ACK 发送完成时间
                    cortex_m::asm::delay(800_000);
                    jump_to_app();
                } else {
                    send_ack(uart, false);
                }
            }
            _ => {
                defmt::warn!("IAP: unknown cmd {}", cmd);
                send_ack(uart, false);
            }
        }
    }
}

#[cortex_m_rt::entry]
fn main() -> ! {
    let mut config = embassy_stm32::Config::default();
    config.rcc = RccConfig {
        hse: Some(Hse {
            freq: Hertz(8_000_000),
            mode: HseMode::Oscillator,
        }),
        sys: Sysclk::PLL1_R,
        pll: Some(Pll {
            source: PllSource::HSE,
            prediv: PllPreDiv::DIV1,
            mul: PllMul::MUL20,
            divp: None,
            divq: Some(PllQDiv::DIV4),
            divr: Some(PllRDiv::DIV2),
        }),
        ..RccConfig::new()
    };
    let p = embassy_stm32::init(config);

    let mut uart_cfg = UartConfig::default();
    uart_cfg.rx_pull = Pull::Up;
    let mut uart = match Uart::new_blocking(p.USART1, p.PA10, p.PA9, uart_cfg) {
        Ok(u) => u,
        Err(_) => loop {
            cortex_m::asm::nop();
        },
    };
    let mut flash = Flash::new_blocking(p.FLASH);
    let mut cp = unsafe { cortex_m::Peripherals::steal() };
    let mut delay = SysTickMs::new(&mut cp.SYST);

    let valid = app_is_valid();
    defmt::info!("IAP bootloader start: app_valid={}", valid);
    tx_bytes(&mut uart, b"BL,ready\r\n");

    if valid {
        // 正常启动：等待短暂时窗接收升级同步字节，无请求则跳转应用
        let mut enter_iap = false;
        for _ in 0..BOOT_WAIT_MS {
            if rx_poll() == Some(SYNC_BYTE) {
                enter_iap = true;
                break;
            }
            delay.wait_ms(1);
        }
        if !enter_iap {
            jump_to_app();
        }
    } else {
        // 应用无效：等待主机同步
        loop {
            if rx_poll() == Some(SYNC_BYTE) {
                break;
            }
        }
    }

    tx_bytes(&mut uart, b"IAP,ready\r\n");
    defmt::info!("IAP mode entered");
    handle_iap(&mut uart, &mut flash)
}
