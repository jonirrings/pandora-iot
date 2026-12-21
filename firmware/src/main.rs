#![no_std]
#![no_main]

extern crate alloc;

use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU8, Ordering};

use embassy_executor::{InterruptExecutor, Spawner};
use embassy_stm32::adc::{Adc, SampleTime};
use embassy_stm32::dac::{Ch1, DacChannel, Value};
use embassy_stm32::exti::ExtiInput;
use embassy_stm32::interrupt::Priority;
use embassy_stm32::interrupt::typelevel::{
    Handler, Interrupt, EXTI1, EXTI9_5, EXTI15_10, RTC_WKUP, TIM2, TIM4, TIM7, USART1,
};
use embassy_stm32::gpio::{Level, Output, Pull, Speed};
use embassy_stm32::mode::{Async, Blocking};
use embassy_stm32::rcc::{
    Config as RccConfig, Hse, HseMode, LsConfig, Pll, PllMul, PllPDiv, PllPreDiv, PllQDiv,
    PllRDiv, PllSource, Sysclk,
};
use embassy_stm32::pac::exti::regs::Lines;
use embassy_stm32::rng::Rng;
use embassy_stm32::rtc::{DateTime, DayOfWeek, Rtc, RtcTimeProvider};
use embassy_stm32::wdg::{IndependentWatchdog, WindowWatchdog};
use embassy_stm32::sdmmc::{Config as SdmmcConfig, Sdmmc};
use embassy_stm32::spi::{Config as SpiConfig, Spi};
use embassy_stm32::time::Hertz;
use embassy_stm32::usart::{Config as UartConfig, Uart, UartTx};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};

mod aht10;
mod ap3216c;
mod audio;
mod config;
mod console;
mod es8388;
mod fat32;
mod font;
mod font_zh;
mod i2c_bitbang;
mod icm20608;
mod ir;
mod jpeg;
mod lcd;
mod net;
mod picture;
mod sd_card;
mod usb_msc;
mod w25q128;
mod wiced;

use static_cell::StaticCell;

#[derive(Clone, Copy)]
enum ConsoleCmd {
    Help,
    Status,
    Page(u8),
    NextPage,
    PrevPage,
    VolSet(u8),
    VolStep(i8),
    Play(u8),
    Pause,
    Stop,
    NextTrack,
    LastRec,
    RecStart,
    RecStop,
    RecToggle,
    LedOn,
    LedOff,
    LedMode(u8),
    DacOn,
    DacOff,
    DacStep,
    Beep(u32),
    Ntp,
    Ping,
    ImuTelem(bool),
    ImuScaled(bool),
    Unknown,
}

fn parse_uint(s: &str) -> Option<u32> {
    if s.is_empty() || s.len() > 5 {
        return None;
    }
    let mut v = 0u32;
    for &b in s.as_bytes() {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v * 10 + (b - b'0') as u32;
    }
    Some(v)
}

fn parse_console_cmd(line: &str) -> ConsoleCmd {
    let mut it = line.split_whitespace();
    let cmd = it.next().unwrap_or("");
    let arg = it.next().unwrap_or("");
    if cmd.eq_ignore_ascii_case("help") || cmd.eq_ignore_ascii_case("?") {
        ConsoleCmd::Help
    } else if cmd.eq_ignore_ascii_case("status") {
        ConsoleCmd::Status
    } else if cmd.eq_ignore_ascii_case("page") {
        if arg.eq_ignore_ascii_case("next") {
            ConsoleCmd::NextPage
        } else if arg.eq_ignore_ascii_case("prev") {
            ConsoleCmd::PrevPage
        } else if let Some(n) = parse_uint(arg) {
            if (1..=PAGE_COUNT as u32).contains(&n) {
                ConsoleCmd::Page((n - 1) as u8)
            } else {
                ConsoleCmd::Unknown
            }
        } else {
            ConsoleCmd::Unknown
        }
    } else if cmd.eq_ignore_ascii_case("next") {
        ConsoleCmd::NextPage
    } else if cmd.eq_ignore_ascii_case("prev") {
        ConsoleCmd::PrevPage
    } else if cmd.eq_ignore_ascii_case("vol") || cmd.eq_ignore_ascii_case("volume") {
        if arg == "+" {
            ConsoleCmd::VolStep(2)
        } else if arg == "-" {
            ConsoleCmd::VolStep(-2)
        } else if let Some(n) = parse_uint(arg) {
            ConsoleCmd::VolSet(n.min(33) as u8)
        } else {
            ConsoleCmd::Unknown
        }
    } else if cmd.eq_ignore_ascii_case("play") {
        if arg.is_empty() {
            ConsoleCmd::Play(255)
        } else if let Some(n) = parse_uint(arg) {
            if n >= 1 && n <= 64 {
                ConsoleCmd::Play((n - 1) as u8)
            } else {
                ConsoleCmd::Unknown
            }
        } else {
            ConsoleCmd::Unknown
        }
    } else if cmd.eq_ignore_ascii_case("pause") {
        ConsoleCmd::Pause
    } else if cmd.eq_ignore_ascii_case("stop") {
        ConsoleCmd::Stop
    } else if cmd.eq_ignore_ascii_case("track") && arg.eq_ignore_ascii_case("next") {
        ConsoleCmd::NextTrack
    } else if cmd.eq_ignore_ascii_case("lastrec") || cmd.eq_ignore_ascii_case("last") {
        ConsoleCmd::LastRec
    } else if cmd.eq_ignore_ascii_case("rec") {
        if arg.eq_ignore_ascii_case("start") {
            ConsoleCmd::RecStart
        } else if arg.eq_ignore_ascii_case("stop") {
            ConsoleCmd::RecStop
        } else {
            ConsoleCmd::RecToggle
        }
    } else if cmd.eq_ignore_ascii_case("led") {
        if arg.eq_ignore_ascii_case("on") {
            ConsoleCmd::LedOn
        } else if arg.eq_ignore_ascii_case("off") || arg.eq_ignore_ascii_case("0") {
            ConsoleCmd::LedOff
        } else if arg.eq_ignore_ascii_case("auto") || arg.eq_ignore_ascii_case("0") {
            ConsoleCmd::LedMode(0)
        } else if arg.eq_ignore_ascii_case("red") || arg.eq_ignore_ascii_case("1") {
            ConsoleCmd::LedMode(1)
        } else if arg.eq_ignore_ascii_case("green") || arg.eq_ignore_ascii_case("2") {
            ConsoleCmd::LedMode(2)
        } else if arg.eq_ignore_ascii_case("blue") || arg.eq_ignore_ascii_case("3") {
            ConsoleCmd::LedMode(3)
        } else {
            ConsoleCmd::Unknown
        }
    } else if cmd.eq_ignore_ascii_case("dac") {
        if arg.eq_ignore_ascii_case("on") {
            ConsoleCmd::DacOn
        } else if arg.eq_ignore_ascii_case("off") {
            ConsoleCmd::DacOff
        } else {
            ConsoleCmd::DacStep
        }
    } else if cmd.eq_ignore_ascii_case("beep") {
        let ms = parse_uint(arg).unwrap_or(120).clamp(10, 5000);
        ConsoleCmd::Beep(ms)
    } else if cmd.eq_ignore_ascii_case("ntp") {
        ConsoleCmd::Ntp
    } else if cmd.eq_ignore_ascii_case("ping") {
        ConsoleCmd::Ping
    } else if cmd.eq_ignore_ascii_case("imu") {
        if arg.eq_ignore_ascii_case("on") || arg.eq_ignore_ascii_case("1") {
            ConsoleCmd::ImuTelem(true)
        } else if arg.eq_ignore_ascii_case("off") || arg.eq_ignore_ascii_case("0") {
            ConsoleCmd::ImuTelem(false)
        } else if arg.eq_ignore_ascii_case("scaled") {
            ConsoleCmd::ImuScaled(true)
        } else if arg.eq_ignore_ascii_case("raw") {
            ConsoleCmd::ImuScaled(false)
        } else {
            ConsoleCmd::Unknown
        }
    } else {
        ConsoleCmd::Unknown
    }
}

fn console_reply(uart: &mut UartTx<'static, Blocking>, s: &str) {
    let _ = uart.blocking_write(s.as_bytes());
    let _ = uart.blocking_write(b"\r\n");
}

// AP6181 的 SDMMC1 驱动需要 'static 生命周期以便 WICED 同步回调中使用
static SDMMC_CELL: StaticCell<Sdmmc<'static>> = StaticCell::new();

// AP6181 SDIO: SDMMC1 + DMA2_CH4
embassy_stm32::bind_interrupts!(struct ApSdIrqs {
    SDMMC1 => embassy_stm32::sdmmc::InterruptHandler<embassy_stm32::peripherals::SDMMC1>;
    DMA2_CHANNEL4 => embassy_stm32::dma::InterruptHandler<embassy_stm32::peripherals::DMA2_CH4>;
});

// USB OTG FS (PA11=DM, PA12=DP) 中断
embassy_stm32::bind_interrupts!(struct UsbIrqs {
    OTG_FS => embassy_stm32::usb::InterruptHandler<embassy_stm32::peripherals::USB_OTG_FS>;
});

// USB 协议栈与 MSC 任务放到高优先级中断执行器 (借用未使用的 TIM7 向量作软件中断),
// 避免主循环的 LCD/传感器/UART 阻塞操作拖慢 USB Bulk 传输。
static USB_EXECUTOR: InterruptExecutor = InterruptExecutor::new();
struct UsbExecHandler;
impl Handler<TIM7> for UsbExecHandler {
    unsafe fn on_interrupt() {
        unsafe { USB_EXECUTOR.on_interrupt() };
    }
}
embassy_stm32::bind_interrupts!(struct UsbExecIrqs {
    TIM7 => UsbExecHandler;
});

type UsbDriver = embassy_stm32::usb::Driver<'static, embassy_stm32::peripherals::USB_OTG_FS>;
type UsbDevice = embassy_usb::UsbDevice<'static, UsbDriver>;
type UsbEpIn = embassy_usb_synopsys_otg::Endpoint<'static, embassy_usb_synopsys_otg::In>;
type UsbEpOut = embassy_usb_synopsys_otg::Endpoint<'static, embassy_usb_synopsys_otg::Out>;
type SdMutex = Mutex<CriticalSectionRawMutex, SdCard>;

static SD_CARD_CELL: StaticCell<SdMutex> = StaticCell::new();
static USB_EP_OUT_BUF: StaticCell<[u8; 256]> = StaticCell::new();
static USB_CFG_DESC_BUF: StaticCell<[u8; 128]> = StaticCell::new();
static USB_BOS_DESC_BUF: StaticCell<[u8; 64]> = StaticCell::new();
static USB_MSOS_DESC_BUF: StaticCell<[u8; 32]> = StaticCell::new();
static USB_CONTROL_BUF: StaticCell<[u8; 64]> = StaticCell::new();
static USB_MSC_CTRL: StaticCell<usb_msc::Control> = StaticCell::new();
static BOOT_RESET_FLAGS: AtomicU32 = AtomicU32::new(0);

// 按键 EXTI: KEY0=PD10(EXTI10), KEY1=PD9(EXTI9), KEY2=PD8(EXTI8)
embassy_stm32::bind_interrupts!(struct KeyIrqs {
    EXTI9_5 => embassy_stm32::exti::InterruptHandler<embassy_stm32::interrupt::typelevel::EXTI9_5>;
    EXTI15_10 => embassy_stm32::exti::InterruptHandler<embassy_stm32::interrupt::typelevel::EXTI15_10>;
});

// 硬件随机数 RNG
embassy_stm32::bind_interrupts!(struct RngIrqs {
    RNG => embassy_stm32::rng::InterruptHandler<embassy_stm32::peripherals::RNG>;
});

struct ConsoleUartHandler;
impl Handler<USART1> for ConsoleUartHandler {
    unsafe fn on_interrupt() {
        unsafe { console::on_irq() };
    }
}
embassy_stm32::bind_interrupts!(struct ConsoleIrqs {
    USART1 => ConsoleUartHandler;
});

use aht10::Aht10;
use ap3216c::Ap3216c;
use config::NodeConfig;
use fat32::Fat32;
use i2c_bitbang::BitI2c;
use icm20608::Icm20608;
use lcd::{
    Lcd, COLOR_BLACK, COLOR_CYAN, COLOR_GREEN, COLOR_HEADER_BG, COLOR_MAGENTA, COLOR_RED,
    COLOR_WHITE, COLOR_YELLOW,
    LCD_HEIGHT, LCD_WIDTH,
};
use sd_card::SdCard;
use w25q128::W25q128;

// 链接 defmt 的 RTT 传输通道与 panic handler
use defmt_rtt as _;
use panic_probe as _;

#[defmt::panic_handler]
fn defmt_panic() -> ! {
    panic_probe::hard_fault()
}

const PAGE_COUNT: u8 = 10;
const PAGE_IMU: u8 = 0;
const PAGE_SYS: u8 = 1;
const PAGE_NET: u8 = 2;
const PAGE_DIAG: u8 = 3;
const PAGE_IR: u8 = 4;
const PAGE_BUZZ: u8 = 5;
const PAGE_ZH: u8 = 6;
const PAGE_IMG: u8 = 7;
const PAGE_PLAY: u8 = 8;
const PAGE_REC: u8 = 9;
static ZH_STYLE: AtomicU8 = AtomicU8::new(0);
static ZH_SAMPLE: AtomicU8 = AtomicU8::new(0);
static IMG_INDEX: AtomicU8 = AtomicU8::new(0);
/// IMU 显示单位: false=原始 ADC 值, true=mg/dps 物理量
static IMU_SCALED: AtomicBool = AtomicBool::new(false);
/// RGB 模式: 0=自动 1Hz 轮换, 1=常亮红, 2=常亮绿, 3=常亮蓝
static LED_MODE: AtomicU8 = AtomicU8::new(0);
/// 红外页 WK_UP 冻结/继续动态刷新
static IR_HOLD: AtomicBool = AtomicBool::new(false);
/// ES8388 耳机输出音量 0..33 (0=-30dB, 30=0dB, 33=+3dB)，默认 24 = -6dB
static AUDIO_VOLUME: AtomicU8 = AtomicU8::new(24);
const IMG_PATHS: [&str; 3] = [
    "PICTURE/PANDORA.BMP",
    "PICTURE/PANDORA.JPG",
    "PICTURE/COLOR_BARS.BMP",
];

/// RGB 指示灯开关 (SYS 页 KEY1 / 遥控 POWER 控制)
static LED_ENABLED: AtomicBool = AtomicBool::new(true);
/// 按键 EXTI 事件位: bit0 KEY0, bit1 KEY1, bit2 KEY2
static KEY_EVENTS: AtomicU8 = AtomicU8::new(0);
static WWDG_ACTIVE: AtomicBool = AtomicBool::new(false);
static AHT_VALID: AtomicBool = AtomicBool::new(false);
static AHT_TEMP_TENTHS: AtomicI32 = AtomicI32::new(0);
static AHT_HUM_TENTHS: AtomicU32 = AtomicU32::new(0);
static AP_VALID: AtomicBool = AtomicBool::new(false);
static AP_IR: AtomicU32 = AtomicU32::new(0);
static AP_PS: AtomicU32 = AtomicU32::new(0);
static AP_ALS: AtomicU32 = AtomicU32::new(0);
static RNG_LAST: AtomicU32 = AtomicU32::new(0);
/// IMU 页 KEY1: 串口/网络 $IMU 遥测输出开关
static IMU_TELEMETRY_ENABLED: AtomicBool = AtomicBool::new(true);
/// 诊断页 KEY1: DAC 阶梯输出开关
static DAC_ENABLED: AtomicBool = AtomicBool::new(true);
static ADC_VREF_RAW: AtomicU32 = AtomicU32::new(0);
static ADC_TEMP_RAW: AtomicU32 = AtomicU32::new(0);
static ADC_TEMP_TENTHS: AtomicI32 = AtomicI32::new(0);
static DAC_LAST: AtomicU32 = AtomicU32::new(0);
static TIM4_TICKS: AtomicU32 = AtomicU32::new(0);
static BEEPING: AtomicBool = AtomicBool::new(false);
static BEEP_DURATION_MS: AtomicU32 = AtomicU32::new(120);
static BEEP_SIGNAL: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// 显示时区偏移 (小时), RTC 内部保存 UTC, 显示时换算为本地时间
static TZ_OFFSET_HOURS: AtomicI32 = AtomicI32::new(8);
/// 最近一次 RTC 校时来源: 0=仅 RTC, 2=TCP $TIME, 3=NTP
static TIME_SYNC_SRC: AtomicU8 = AtomicU8::new(0);
/// 启动/联网等待期间由 TIM4 中断驱动 RGB 指示, 进入主循环后关闭
static BOOT_LED_ACTIVE: AtomicBool = AtomicBool::new(true);
static BOOT_LED_STEP: AtomicU8 = AtomicU8::new(0);
static TIM4_SUBTICKS: AtomicU8 = AtomicU8::new(0);

// TIM4 4Hz 更新中断: 每 4 次累加 1Hz 计数; 启动阶段同时驱动 RGB 灯
struct Tim4Handler;
impl Handler<TIM4> for Tim4Handler {
    unsafe fn on_interrupt() {
        let regs = embassy_stm32::pac::TIM4;
        regs.sr().modify(|w| w.set_uif(false));
        let sub_old = TIM4_SUBTICKS.fetch_add(1, Ordering::Relaxed);
        let sub = if sub_old >= 3 {
            TIM4_SUBTICKS.store(0, Ordering::Relaxed);
            TIM4_TICKS.fetch_add(1, Ordering::Relaxed);
            0u8
        } else {
            sub_old + 1
        };
        if BOOT_LED_ACTIVE.load(Ordering::Relaxed) {
            // 初始化阶段保持原有效果: 4Hz 三色轮换
            let step = BOOT_LED_STEP.fetch_add(1, Ordering::Relaxed) % 3;
            embassy_stm32::pac::GPIOE.bsrr().write(|w| match step {
                0 => {
                    w.set_br(7, true); // red on (active low)
                    w.set_bs(8, true);
                    w.set_bs(9, true);
                }
                1 => {
                    w.set_bs(7, true);
                    w.set_br(8, true);
                    w.set_bs(9, true);
                }
                _ => {
                    w.set_bs(7, true);
                    w.set_bs(8, true);
                    w.set_br(9, true);
                }
            });
        } else if LED_ENABLED.load(Ordering::Relaxed) {
            let mode = LED_MODE.load(Ordering::Relaxed);
            if mode == 0 {
                // 初始化完成后 1Hz 闪一次: 每次亮 250ms, 按 R/G/B 轮换颜色
                if sub == 0 {
                    let c = TIM4_TICKS.load(Ordering::Relaxed) % 3;
                    embassy_stm32::pac::GPIOE.bsrr().write(|w| match c {
                        0 => {
                            w.set_br(7, true);
                            w.set_bs(8, true);
                            w.set_bs(9, true);
                        }
                        1 => {
                            w.set_bs(7, true);
                            w.set_br(8, true);
                            w.set_bs(9, true);
                        }
                        _ => {
                            w.set_bs(7, true);
                            w.set_bs(8, true);
                            w.set_br(9, true);
                        }
                    });
                } else if sub == 1 {
                    embassy_stm32::pac::GPIOE.bsrr().write(|w| {
                        w.set_bs(7, true);
                        w.set_bs(8, true);
                        w.set_bs(9, true);
                    });
                }
            } else {
                // 常亮指定颜色 (PE7/8/9 低有效)
                embassy_stm32::pac::GPIOE.bsrr().write(|w| match mode {
                    1 => {
                        w.set_br(7, true);
                        w.set_bs(8, true);
                        w.set_bs(9, true);
                    }
                    2 => {
                        w.set_bs(7, true);
                        w.set_br(8, true);
                        w.set_bs(9, true);
                    }
                    _ => {
                        w.set_bs(7, true);
                        w.set_bs(8, true);
                        w.set_br(9, true);
                    }
                });
            }
        } else {
            embassy_stm32::pac::GPIOE.bsrr().write(|w| {
                w.set_bs(7, true);
                w.set_bs(8, true);
                w.set_bs(9, true);
            });
        }
    }
}
embassy_stm32::bind_interrupts!(struct Tim4Irqs {
    TIM4 => Tim4Handler;
});

static IR_WAKE_PENDING: AtomicBool = AtomicBool::new(false);
static WKUP_COUNT: AtomicU32 = AtomicU32::new(0);

// PB1 (红外) EXTI1 下降沿唤醒 (PB1 同时作为 TIM3_CH4 输入捕获)
struct Exti1Handler;
impl Handler<EXTI1> for Exti1Handler {
    unsafe fn on_interrupt() {
        embassy_stm32::pac::EXTI
            .pr(0)
            .write_value(Lines(1 << 1));
        IR_WAKE_PENDING.store(true, Ordering::Relaxed);
    }
}

// RTC 周期唤醒 (Stop2 下慢闪 RGB / 喂看门狗)
struct RtcWkupHandler;
impl Handler<RTC_WKUP> for RtcWkupHandler {
    unsafe fn on_interrupt() {
        let rtc = embassy_stm32::pac::RTC;
        rtc.isr().modify(|w| w.set_wutf(false));
        embassy_stm32::pac::EXTI
            .pr(0)
            .write_value(Lines(1 << 20));
    }
}

embassy_stm32::bind_interrupts!(struct StandbyIrqs {
    EXTI1 => Exti1Handler;
    RTC_WKUP => RtcWkupHandler;
});

fn iwdg_pet_hw() {
    embassy_stm32::pac::IWDG.kr().write(|w| {
        w.set_key(embassy_stm32::pac::iwdg::vals::Key::RESET);
    });
}

/// 用 TIM4 (10kHz, 100us 计数) 做短暂精确延时, 用于待机慢闪与红外帧等待
fn tim4_delay_ms(ms: u32) {
    let start = embassy_stm32::pac::TIM4.cnt().read().cnt() as u32;
    let target = ms * 10;
    loop {
        let now = embassy_stm32::pac::TIM4.cnt().read().cnt() as u32;
        let elapsed = if now >= start {
            now - start
        } else {
            now + 10_000 - start
        };
        if elapsed >= target {
            break;
        }
    }
}

/// 原始读取唤醒/活动按键: bit0 KEY0(PD10), bit1 KEY1(PD9), bit2 KEY2(PD8), bit3 WK_UP(PC13 高有效)
fn read_wake_keys() -> u8 {
    use embassy_stm32::pac::gpio::vals::Idr;
    let gd = embassy_stm32::pac::GPIOD.idr().read();
    let mut m = 0u8;
    if gd.idr(10) == Idr::LOW {
        m |= 1;
    }
    if gd.idr(9) == Idr::LOW {
        m |= 2;
    }
    if gd.idr(8) == Idr::LOW {
        m |= 4;
    }
    let gc = embassy_stm32::pac::GPIOC.idr().read();
    if gc.idr(13) == Idr::HIGH {
        m |= 8;
    }
    m
}

/// 配置 PB1 的 EXTI1 下降沿 (与 TIM3_CH4 AF2 复用同一引脚)
fn configure_standby_exti1() {
    use embassy_stm32::pac::{EXTI, SYSCFG};
    SYSCFG.exticr(0).modify(|w| w.set_exti(1, 1)); // EXTICR1 line1 -> Port B
    EXTI.rtsr(0).modify(|w| w.set_line(1, false));
    EXTI.ftsr(0).modify(|w| w.set_line(1, true));
    EXTI.imr(0).modify(|w| w.set_line(1, true));
    EXTI.pr(0).write_value(Lines(1 << 1));
    EXTI1::unpend();
    unsafe { EXTI1::enable() };
}

/// 配置 RTC 周期唤醒: LSE/16=2048Hz, WUT=4095 -> 2s; EXTI line 20 上升沿唤醒 Stop2
fn rtc_wakeup_enable() {
    use embassy_stm32::pac::rtc::vals::Wucksel;
    use embassy_stm32::pac::{EXTI, PWR, RTC};
    PWR.cr1().modify(|w| w.set_dbp(true));
    RTC.wpr().write(|w| w.set_key(0xCA));
    RTC.wpr().write(|w| w.set_key(0x53));
    RTC.cr().modify(|w| w.set_wute(false));
    while !RTC.isr().read().wutwf() {}
    RTC.isr().modify(|w| w.set_wutf(false));
    RTC.cr().modify(|w| w.set_wucksel(Wucksel::DIV16));
    RTC.wutr().write(|w| w.set_wut(4095)); // (4095+1)/2048Hz = 2s
    RTC.cr().modify(|w| w.set_wute(true));
    RTC.cr().modify(|w| w.set_wutie(true));
    EXTI.rtsr(0).modify(|w| w.set_line(20, true));
    EXTI.ftsr(0).modify(|w| w.set_line(20, false));
    EXTI.imr(0).modify(|w| w.set_line(20, true));
    EXTI.pr(0).write_value(Lines(1 << 20));
    RTC_WKUP::unpend();
    unsafe { RTC_WKUP::enable() };
}

fn rtc_wakeup_disable() {
    use embassy_stm32::pac::{EXTI, RTC};
    RTC.cr().modify(|w| {
        w.set_wute(false);
        w.set_wutie(false);
    });
    RTC.isr().modify(|w| w.set_wutf(false));
    EXTI.imr(0).modify(|w| w.set_line(20, false));
    EXTI.pr(0).write_value(Lines(1 << 20));
    RTC_WKUP::disable();
    RTC_WKUP::unpend();
}

/// Stop2 唤醒后 HSI16 -> PLL(16/4*40=160MHz, R/2=80MHz, Q/4=40MHz) 恢复系统时钟
fn restore_clocks_after_stop() {
    use embassy_stm32::pac::rcc::vals::{
        Adcsel, Clk48sel, Pllm, Plln, Pllp, Pllq, Pllr, Pllsrc, Sai1sel, Sw,
    };
    use embassy_stm32::pac::{FLASH, RCC};
    // 若 WFI 未真正进入 Stop2 (仍由 PLL 运行), 不要关闭正在使用的 PLL
    if RCC.cfgr().read().sw() == Sw::PLL1_R && RCC.cr().read().pllon() {
        return;
    }
    RCC.cr().modify(|w| w.set_hsion(true));
    while !RCC.cr().read().hsirdy() {}
    if RCC.cr().read().pllon() {
        RCC.cr().modify(|w| w.set_pllon(false));
    }
    while RCC.cr().read().pllrdy() {}
    if RCC.cr().read().pllsai1on() {
        RCC.cr().modify(|w| w.set_pllsai1on(false));
    }
    while RCC.cr().read().pllsai1rdy() {}
    if RCC.cr().read().pllsai2on() {
        RCC.cr().modify(|w| w.set_pllsai2on(false));
    }
    while RCC.cr().read().pllsai2rdy() {}
    if RCC.cfgr().read().sw() != Sw::HSI {
        RCC.cfgr().modify(|w| w.set_sw(Sw::HSI));
        while RCC.cfgr().read().sws() != Sw::HSI {}
    }
    FLASH.acr().modify(|w| w.set_latency(4));
    RCC.pllcfgr().modify(|w| {
        w.set_pllsrc(Pllsrc::HSI);
        w.set_pllm(Pllm::DIV4);
        w.set_plln(Plln::MUL40);
        w.set_pllq(Pllq::DIV4);
        w.set_pllqen(true);
        w.set_pllren(true);
        w.set_pllr(Pllr::DIV2);
    });
    // PLLSAI1 与 PLL1 共用输入 HSI16/4=4MHz: 4MHz * 48 / 4 = 48MHz 给 USB/SDMMC
    RCC.pllsai1cfgr().write(|w| {
        w.set_plln(Plln::MUL48);
        w.set_pllq(Pllq::DIV4);
        w.set_pllqen(true);
    });
    // PLLSAI2: 4MHz * 79 / 7 = 45.142857MHz -> SAI1 44.1kHz (MCKDIV=/4，约 44.085kHz)
    RCC.pllsai2cfgr().write(|w| {
        w.set_plln(Plln::MUL79);
        w.set_pllp(Pllp::DIV7);
        w.set_pllpen(true);
    });
    RCC.cr().modify(|w| w.set_pllon(true));
    RCC.cr().modify(|w| w.set_pllsai1on(true));
    RCC.cr().modify(|w| w.set_pllsai2on(true));
    while !RCC.cr().read().pllrdy() {}
    while !RCC.cr().read().pllsai1rdy() {}
    while !RCC.cr().read().pllsai2rdy() {}
    RCC.cfgr().modify(|w| w.set_sw(Sw::PLL1_R));
    while RCC.cfgr().read().sws() != Sw::PLL1_R {}
    RCC.ccipr().modify(|w| {
        w.set_clk48sel(Clk48sel::PLLSAI1_Q);
        w.set_adcsel(Adcsel::SYS);
        w.set_sai1sel(Sai1sel::PLLSAI2_P);
    });
}

/// 进入 STOP2 等待任一唤醒源 (WK_UP/KEY/IR/RTC)
fn stop2_wfi() {
    use embassy_stm32::pac::pwr::vals::Lpms;
    use embassy_stm32::pac::rcc::vals::Stopwuck;
    use embassy_stm32::pac::{EXTI, PWR, RCC};
    let mut scb: cortex_m::peripheral::SCB = unsafe { core::mem::transmute(()) };
    cortex_m::interrupt::free(|_| {
        {
            RCC.cfgr().modify(|w| w.set_stopwuck(Stopwuck::HSI));
            PWR.cr1().modify(|w| w.set_lpms(Lpms::STOP2));
            EXTI.pr(0).write_value(Lines(0xFFFF_FFFF));
            EXTI.pr(1).write_value(Lines(0xFFFF_FFFF));
            EXTI1::unpend();
            EXTI9_5::unpend();
            EXTI15_10::unpend();
            RTC_WKUP::unpend();
            scb.set_sleepdeep();
            cortex_m::asm::dsb();
            cortex_m::asm::wfi();
            scb.clear_sleepdeep();
            PWR.cr1().modify(|w| w.set_lpms(Lpms::STOP0));
        }
    });
}

/// 待机循环: 背光关闭, 每 2s RTC 唤醒慢闪 RGB (亮 15ms), 喂看门狗;
/// 任意板载按键 / WK_UP / 红外遥控 POWER 立即唤醒退出
fn standby_loop(
    red: &mut Output<'static>,
    green: &mut Output<'static>,
    blue: &mut Output<'static>,
) -> u8 {
    // 暂停 embassy 时间驱动 TIM2 中断, 避免 WFI 被周期 tick 立即唤醒
    TIM2::disable();
    TIM2::unpend();
    TIM4::disable();
    TIM4::unpend();
    embassy_stm32::pac::TIM2.sr().modify(|w| w.set_uif(false));
    embassy_stm32::pac::TIM2.dier().modify(|w| w.set_uie(false));
    embassy_stm32::pac::TIM4.sr().modify(|w| w.set_uif(false));
    configure_standby_exti1();
    rtc_wakeup_enable();
    let mut flash_idx: u8 = 0;
    let wake_reason: u8;

    loop {
        let keys = read_wake_keys();
        if keys != 0 {
            wake_reason = keys;
            break;
        }
        IR_WAKE_PENDING.store(false, Ordering::Relaxed);
        ir::prepare_standby();
        red.set_high();
        green.set_high();
        blue.set_high();
        wwdg_pet();
        iwdg_pet_hw();
        stop2_wfi();
        // 被 EXTI/RTC 唤醒后立即恢复时钟
        restore_clocks_after_stop();
        wwdg_pet();
        iwdg_pet_hw();
        let ir_woke = IR_WAKE_PENDING.swap(false, Ordering::Relaxed);
        let keys = read_wake_keys();
        if keys != 0 {
            wake_reason = keys;
            break;
        }
        if ir_woke {
            ir::arm_after_wake();
            let mut power = false;
            // 等待完整 NEC 帧解码 (~67ms), 期间每 ~8ms 喂一次 WWDG
            for _ in 0..12 {
                tim4_delay_ms(8);
                wwdg_pet();
                while let Some(ev) = ir::scan() {
                    if ev.repeat == 0 && ev.key == 162 {
                        power = true;
                    }
                }
                if power {
                    break;
                }
            }
            if power {
                wake_reason = 0x10;
                break;
            }
            continue; // 非 POWER 红外键忽略, 继续待机
        }
        // RTC 周期唤醒: 慢闪 RGB (减少亮灯时间 150ms->15ms, 间隔增到 2s)
        if LED_ENABLED.load(Ordering::Relaxed) {
            let c = flash_idx % 3;
            flash_idx = flash_idx.wrapping_add(1);
            match c {
                0 => {
                    red.set_low();
                    green.set_high();
                    blue.set_high();
                }
                1 => {
                    red.set_high();
                    green.set_low();
                    blue.set_high();
                }
                _ => {
                    red.set_high();
                    green.set_high();
                    blue.set_low();
                }
            }
            wwdg_pet();
            tim4_delay_ms(15);
        }
        red.set_high();
        green.set_high();
        blue.set_high();
    }

    rtc_wakeup_disable();
    embassy_stm32::pac::EXTI
        .imr(0)
        .modify(|w| w.set_line(1, false));
    embassy_stm32::pac::EXTI
        .pr(0)
        .write_value(Lines(1 << 1));
    EXTI1::unpend();
    ir::arm_after_wake();
    TIM2::unpend();
    embassy_stm32::pac::TIM2.sr().modify(|w| w.set_uif(false));
    embassy_stm32::pac::TIM2.dier().modify(|w| w.set_uie(true));
    unsafe { TIM2::enable() };
    embassy_stm32::pac::TIM4.sr().modify(|w| w.set_uif(false));
    TIM4::unpend();
    unsafe { TIM4::enable() };
    red.set_high();
    green.set_high();
    blue.set_high();
    wake_reason
}

/// 供 wiced 泵/阻塞等待期间顺手喂窗口看门狗 (window=0 时任意时刻喂狗安全)
pub(crate) fn wwdg_pet() {
    if WWDG_ACTIVE.load(Ordering::Relaxed) {
        embassy_stm32::pac::WWDG.cr().write(|cr| {
            cr.set_t(125); // timeout=25ms, prescaler x8 -> T=0x7D
            cr.set_wdga(true);
        });
        // 阻塞等待 (如 TF 卡写编程/USB MSC 访问) 期间一并喂 IWDG
        iwdg_pet_hw();
    }
}

// AP6181 WiFi 状态 (网络页显示)
const WIFI_ST_NONE: u8 = 0;
const WIFI_ST_INIT_FAIL: u8 = 1;
const WIFI_ST_READY: u8 = 2;
const WIFI_ST_JOINING: u8 = 3;
const WIFI_ST_JOINED: u8 = 4;
const WIFI_ST_TCP: u8 = 5;
static WIFI_STATE: AtomicU8 = AtomicU8::new(WIFI_ST_NONE);
static WIFI_LAST_ERR: AtomicI32 = AtomicI32::new(0);
static WIFI_MAC: [AtomicU8; 6] = [
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
];
static WIFI_MAC_VALID: AtomicBool = AtomicBool::new(false);
static NET_TX_COUNT: AtomicU32 = AtomicU32::new(0);
static NET_NTP_STATE: AtomicU8 = AtomicU8::new(0);
static NET_NTP_SOURCE: AtomicU8 = AtomicU8::new(0);
static NET_NTP_VALID: AtomicBool = AtomicBool::new(false);
static NET_NTP_IS_V6: AtomicBool = AtomicBool::new(false);
static NET_NTP_ADDR: [AtomicU8; 16] = [
    AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0),
    AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0),
    AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0),
    AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0),
];
static NET_IP_VALID: AtomicBool = AtomicBool::new(false);
static NET_LOCAL_IP: [AtomicU8; 4] = [
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
];
static NET_TARGET_VALID: AtomicBool = AtomicBool::new(false);
static NET_TARGET_IS_V6: AtomicBool = AtomicBool::new(false);
static NET_TARGET_ADDR: [AtomicU8; 16] = [
    AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0),
    AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0),
    AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0),
    AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0),
];
static NET_LOCAL_V6_VALID: AtomicBool = AtomicBool::new(false);
static NET_LOCAL_V6: [AtomicU8; 16] = [
    AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0),
    AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0),
    AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0),
    AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0),
];

/// 固定大小栈缓冲, 用于格式化一行文本
struct LineBuf {
    buf: [u8; 64],
    len: usize,
}

impl LineBuf {
    fn new() -> Self {
        Self {
            buf: [0; 64],
            len: 0,
        }
    }
    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl core::fmt::Write for LineBuf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let b = s.as_bytes();
        let n = b.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&b[..n]);
        self.len += n;
        Ok(())
    }
}

/// 用固定宽度格式在 LCD 上显示一个数值
fn show_value(lcd: &mut Lcd, x: u16, y: u16, args: core::fmt::Arguments) {
    let mut lb = LineBuf::new();
    let _ = core::fmt::write(&mut lb, args);
    lcd.show_string(x, y, lb.as_str(), COLOR_YELLOW, COLOR_BLACK);
}

/// 外设检测结果 (系统信息页显示)
struct SysInfo {
    imu_ok: bool,
    flash_ok: bool,
    flash_id: [u8; 3],
    flash_rw_ok: bool,
    sd_ok: bool,
    sd_type: u8,
    sd_sectors: u32,
    cfg_ok: bool,
    fw_status: u8,
}

const FW_UNKNOWN: u8 = 0;
const FW_NO_FILE: u8 = 1;
const FW_UP_TO_DATE: u8 = 2;
const FW_FLASHED: u8 = 3;
const FW_BAD: u8 = 4;
const FW_ERROR: u8 = 5;

fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = y as i64 - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = ((m as i64) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    (y as i32, m as u32, d as u32)
}

fn weekday_from_days(days: i64) -> DayOfWeek {
    match (days + 4).rem_euclid(7) {
        0 => DayOfWeek::Sunday,
        1 => DayOfWeek::Monday,
        2 => DayOfWeek::Tuesday,
        3 => DayOfWeek::Wednesday,
        4 => DayOfWeek::Thursday,
        5 => DayOfWeek::Friday,
        _ => DayOfWeek::Saturday,
    }
}

fn unix_to_datetime(secs: i64) -> Option<DateTime> {
    let days = secs.div_euclid(86400);
    let sod = secs.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    DateTime::from(
        y as u16,
        m as u8,
        d as u8,
        weekday_from_days(days),
        (sod / 3600) as u8,
        ((sod % 3600) / 60) as u8,
        (sod % 60) as u8,
        0,
    )
    .ok()
}

fn datetime_to_unix(dt: &DateTime) -> i64 {
    let days = days_from_civil(dt.year() as i32, dt.month() as u32, dt.day() as u32);
    days * 86400 + dt.hour() as i64 * 3600 + dt.minute() as i64 * 60 + dt.second() as i64
}

/// 标题栏时间: RTC 存 UTC, 按配置时区换算为本地时间并显示 UTC±N 标记
/// 布局: [日期时间 19 字符 x4..155] [UTC±N x160..207] [页码 x212..235]
fn show_header_time(lcd: &mut Lcd, rtc: &RtcTimeProvider) {
    let tz = TZ_OFFSET_HOURS.load(Ordering::Relaxed);
    let mut lb = LineBuf::new();
    let mut rendered = false;
    if let Ok(utc) = rtc.now() {
        let local_secs = datetime_to_unix(&utc) + tz as i64 * 3600;
        if let Some(dt) = unix_to_datetime(local_secs) {
            let _ = core::fmt::write(
                &mut lb,
                format_args!(
                    "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                    dt.year(),
                    dt.month(),
                    dt.day(),
                    dt.hour(),
                    dt.minute(),
                    dt.second()
                ),
            );
            rendered = true;
        }
    }
    if !rendered {
        let _ = core::fmt::write(&mut lb, format_args!("----.--.-- --:--:--"));
    }
    lcd.show_string(0, 4, lb.as_str(), COLOR_WHITE, COLOR_HEADER_BG);

    // 固定 6 字符宽 (不足补空格), 避免每秒 fill_rect 清空时区区域导致字符缓存全部失效
    let mut tzb = LineBuf::new();
    if tz == 0 {
        let _ = core::fmt::write(&mut tzb, format_args!("UTC"));
    } else {
        let _ = core::fmt::write(&mut tzb, format_args!("UTC{:+}", tz));
    }
    while tzb.len < 6 {
        tzb.buf[tzb.len] = b' ';
        tzb.len += 1;
    }
    lcd.show_string(152, 4, tzb.as_str(), COLOR_CYAN, COLOR_HEADER_BG);
}

/// 标题栏: 日期时间 + 时区标记 + 右侧页码
/// 页码右对齐到屏幕右边缘 (最多 "10/10" 5 字符 = 40px，占 x200..239)
fn show_page_indicator(lcd: &mut Lcd, page: u8, clear_area: bool) {
    if clear_area {
        lcd.fill_rect(200, 0, LCD_WIDTH - 1, 23, COLOR_HEADER_BG);
    }
    let mut lb = LineBuf::new();
    let _ = core::fmt::write(&mut lb, format_args!("{}/{}", page + 1, PAGE_COUNT));
    let x = LCD_WIDTH.saturating_sub((lb.len as u16) * 8);
    lcd.show_string(x, 4, lb.as_str(), COLOR_WHITE, COLOR_HEADER_BG);
}

fn draw_header(lcd: &mut Lcd, page: u8, rtc: &RtcTimeProvider) {
    lcd.fill_rect(0, 0, LCD_WIDTH - 1, 23, COLOR_HEADER_BG);
    show_header_time(lcd, rtc);
    show_page_indicator(lcd, page, false);
}

/// 翻页时只刷新标题栏右侧页码区域, 避免整条标题栏/时间重绘
fn show_header_page(lcd: &mut Lcd, page: u8) {
    show_page_indicator(lcd, page, true);
}

/// 请求切换页面: 目标页与当前页相同时跳过整页重绘
fn request_page(page: &mut u8, page_changed: &mut bool, target: u8) {
    if *page == target {
        defmt::info!("page {} already active, skip redraw", target + 1);
        return;
    }
    *page = target;
    *page_changed = true;
}

fn draw_play_volume(lcd: &mut Lcd) {
    let vol = AUDIO_VOLUME.load(Ordering::Relaxed) as i16;
    let mut lb = LineBuf::new();
    let _ = core::fmt::write(&mut lb, format_args!("Vol: {:+}dB (VOL+/-)", vol - 30));
    lcd.fill_rect(8, 178, 232, 193, COLOR_BLACK);
    lcd.show_string(8, 178, lb.as_str(), COLOR_GREEN, COLOR_BLACK);
}

fn adjust_volume(i2c: &mut BitI2c, delta: i8) {
    let cur = AUDIO_VOLUME.load(Ordering::Relaxed) as i16;
    let next = (cur + delta as i16).clamp(0, 33) as u8;
    if next != cur as u8 {
        AUDIO_VOLUME.store(next, Ordering::Relaxed);
        let _ = es8388::set_volume(i2c, next);
        defmt::info!("VOL: step={} db={}", next as u32, next as i16 - 30);
    }
}

fn trigger_beep_ms(ms: u32) -> bool {
    if !BEEPING.swap(true, Ordering::Relaxed) {
        BEEP_DURATION_MS.store(ms, Ordering::Relaxed);
        BEEP_SIGNAL.signal(());
        true
    } else {
        false
    }
}

fn trigger_beep() -> bool {
    trigger_beep_ms(120)
}

fn led_mode_name(mode: u8) -> &'static str {
    match mode {
        1 => "RED",
        2 => "GREEN",
        3 => "BLUE",
        _ => "AUTO",
    }
}

fn apply_rgb(red: &mut Output<'static>, green: &mut Output<'static>, blue: &mut Output<'static>, on: bool, mode: u8) {
    if !on {
        red.set_high();
        green.set_high();
        blue.set_high();
        return;
    }
    match mode {
        1 => {
            red.set_low();
            green.set_high();
            blue.set_high();
        }
        2 => {
            red.set_high();
            green.set_low();
            blue.set_high();
        }
        3 => {
            red.set_high();
            green.set_high();
            blue.set_low();
        }
        _ => {}
    }
}

/// 页脚 (y206..239): 第 1 行 K2/K0 翻页 + KEY1 动作，第 2 行 WK_UP 动作
fn draw_footer(lcd: &mut Lcd, page: u8) {
    lcd.fill_rect(0, 206, LCD_WIDTH - 1, LCD_HEIGHT - 1, COLOR_BLACK);
    lcd.show_string(6, 206, "K2:< K0:>", COLOR_CYAN, COLOR_BLACK);
    let mut k1 = LineBuf::new();
    let mut wk = LineBuf::new();
    let mut k1_col = COLOR_YELLOW;
    let mut wk_col = COLOR_GREEN;
    match page {
        PAGE_IMU => {
            let on = IMU_TELEMETRY_ENABLED.load(Ordering::Relaxed);
            let _ = core::fmt::write(&mut k1, format_args!("K1:TELEM {}", if on { "ON" } else { "OFF" }));
            k1_col = if on { COLOR_GREEN } else { COLOR_YELLOW };
            let _ = core::fmt::write(
                &mut wk,
                format_args!("WK_UP:UNITS {}", if IMU_SCALED.load(Ordering::Relaxed) { "SCALED" } else { "RAW" }),
            );
        }
        PAGE_SYS => {
            let on = LED_ENABLED.load(Ordering::Relaxed);
            let _ = core::fmt::write(&mut k1, format_args!("K1:LED {}", if on { "ON" } else { "OFF" }));
            k1_col = if on { COLOR_GREEN } else { COLOR_YELLOW };
            let _ = core::fmt::write(
                &mut wk,
                format_args!("WK_UP:LED {}", led_mode_name(LED_MODE.load(Ordering::Relaxed))),
            );
        }
        PAGE_NET => {
            let _ = core::fmt::write(&mut k1, format_args!("K1:NTP SYNC"));
            let _ = core::fmt::write(&mut wk, format_args!("WK_UP:SEND PING"));
        }
        PAGE_DIAG => {
            let on = DAC_ENABLED.load(Ordering::Relaxed);
            let _ = core::fmt::write(&mut k1, format_args!("K1:DAC {}", if on { "ON" } else { "OFF" }));
            k1_col = if on { COLOR_GREEN } else { COLOR_YELLOW };
            let _ = core::fmt::write(&mut wk, format_args!("WK_UP:DAC STEP+"));
        }
        PAGE_IR => {
            let _ = core::fmt::write(&mut k1, format_args!("K1:CLEAR STATS"));
            let hold = IR_HOLD.load(Ordering::Relaxed);
            let _ = core::fmt::write(&mut wk, format_args!("WK_UP:HOLD {}", if hold { "ON" } else { "OFF" }));
            wk_col = if hold { COLOR_YELLOW } else { COLOR_GREEN };
        }
        PAGE_BUZZ => {
            let _ = core::fmt::write(&mut k1, format_args!("K1:BEEP 120ms"));
            let _ = core::fmt::write(&mut wk, format_args!("WK_UP:BEEP 500ms"));
        }
        PAGE_ZH => {
            let _ = core::fmt::write(&mut k1, format_args!("K1:COLOR STYLE"));
            let _ = core::fmt::write(
                &mut wk,
                format_args!("WK_UP:SAMPLE {}/2", ZH_SAMPLE.load(Ordering::Relaxed) + 1),
            );
        }
        PAGE_IMG => {
            let _ = core::fmt::write(&mut k1, format_args!("K1:NEXT IMG"));
            let _ = core::fmt::write(&mut wk, format_args!("WK_UP:PREV IMG"));
        }
        PAGE_PLAY => {
            let _ = core::fmt::write(&mut k1, format_args!("K1:PLAY/PAUSE"));
            let _ = core::fmt::write(&mut wk, format_args!("WK_UP:NEXT TRACK"));
        }
        PAGE_REC => {
            let _ = core::fmt::write(&mut k1, format_args!("K1:REC/STOP"));
            let _ = core::fmt::write(&mut wk, format_args!("WK_UP:PLAY LAST REC"));
        }
        _ => {}
    }
    lcd.show_string(96, 206, k1.as_str(), k1_col, COLOR_BLACK);
    lcd.show_string(6, 222, wk.as_str(), wk_col, COLOR_BLACK);
}

fn show_led_row(lcd: &mut Lcd, y: u16, led_on: bool) {
    lcd.show_string(12, y, "RGB LED :", COLOR_CYAN, COLOR_BLACK);
    lcd.fill_rect(120, y, 232, y + 15, COLOR_BLACK);
    if led_on {
        let mut lb = LineBuf::new();
        let _ = core::fmt::write(
            &mut lb,
            format_args!("ON {}", led_mode_name(LED_MODE.load(Ordering::Relaxed))),
        );
        lcd.show_string(120, y, lb.as_str(), COLOR_GREEN, COLOR_BLACK);
    } else {
        lcd.show_string(120, y, "OFF", COLOR_RED, COLOR_BLACK);
    }
}

fn show_tf_imu(lcd: &mut Lcd, sd_ok: bool) {
    if sd_ok {
        lcd.show_string(170, 28, "TF:OK", COLOR_GREEN, COLOR_BLACK);
    } else {
        lcd.show_string(170, 28, "TF:--", COLOR_RED, COLOR_BLACK);
    }
}

/// 页面 0: IMU 实时数据 (静态部分)
fn draw_imu_page_static(lcd: &mut Lcd, imu_ok: bool, sd_ok: bool) {
    if imu_ok {
        lcd.show_string(12, 28, "ICM20608 online", COLOR_GREEN, COLOR_BLACK);
    } else {
        lcd.show_string(12, 28, "ICM20608 error!", COLOR_RED, COLOR_BLACK);
    }
    show_tf_imu(lcd, sd_ok);
    const LABEL_X: u16 = 40;
    let labels: [&str; 7] = [
        "Accel X:",
        "Accel Y:",
        "Accel Z:",
        "Gyro  X:",
        "Gyro  Y:",
        "Gyro  Z:",
        "Temp   :",
    ];
    for (i, label) in labels.iter().enumerate() {
        lcd.show_string(LABEL_X, 52 + i as u16 * 22, label, COLOR_CYAN, COLOR_BLACK);
    }
}

/// 页面 1: 外设状态
fn draw_sys_page(lcd: &mut Lcd, info: &SysInfo, led_on: bool) {
    let row_y = |i: u16| 34 + i * 21;

    // ICM20608
    lcd.show_string(12, row_y(0), "ICM20608:", COLOR_CYAN, COLOR_BLACK);
    if info.imu_ok {
        lcd.show_string(120, row_y(0), "online", COLOR_GREEN, COLOR_BLACK);
    } else {
        lcd.show_string(120, row_y(0), "error", COLOR_RED, COLOR_BLACK);
    }

    // W25Q128 JEDEC ID + 读写自检合并为一行
    lcd.show_string(12, row_y(1), "W25Q128 :", COLOR_CYAN, COLOR_BLACK);
    if info.flash_ok {
        let mut v = LineBuf::new();
        let _ = core::fmt::write(
            &mut v,
            format_args!(
                "{:02X} {:02X} {:02X} {}",
                info.flash_id[0],
                info.flash_id[1],
                info.flash_id[2],
                if info.flash_rw_ok { "OK" } else { "RW!" }
            ),
        );
        lcd.show_string(110, row_y(1), v.as_str(), if info.flash_rw_ok { COLOR_GREEN } else { COLOR_YELLOW }, COLOR_BLACK);
    } else {
        lcd.show_string(110, row_y(1), "not found", COLOR_RED, COLOR_BLACK);
    }

    // TF 卡 (实时检测)
    lcd.show_string(12, row_y(2), "TF Card :", COLOR_CYAN, COLOR_BLACK);
    if info.sd_ok {
        let mut v = LineBuf::new();
        let kind = if info.sd_type == 0x06 { "SDHC" } else { "SD" };
        let mb = (info.sd_sectors as u64 * 512) / (1024 * 1024);
        let _ = core::fmt::write(&mut v, format_args!("{} {}MB", kind, mb));
        lcd.show_string(110, row_y(2), v.as_str(), COLOR_GREEN, COLOR_BLACK);
    } else {
        lcd.show_string(110, row_y(2), "not inserted", COLOR_RED, COLOR_BLACK);
    }

    // TF 卡 pandora.cfg
    lcd.show_string(12, row_y(3), "TF Config:", COLOR_CYAN, COLOR_BLACK);
    if info.cfg_ok {
        lcd.show_string(110, row_y(3), "OK", COLOR_GREEN, COLOR_BLACK);
    } else if info.sd_ok {
        lcd.show_string(110, row_y(3), "missing/bad", COLOR_YELLOW, COLOR_BLACK);
    } else {
        lcd.show_string(110, row_y(3), "--", COLOR_RED, COLOR_BLACK);
    }

    // TF 卡 WiFi 固件
    lcd.show_string(12, row_y(4), "TF WiFi FW:", COLOR_CYAN, COLOR_BLACK);
    let (fw_txt, fw_col) = match info.fw_status {
        FW_UP_TO_DATE => ("up-to-date", COLOR_GREEN),
        FW_FLASHED => ("flashed OK", COLOR_GREEN),
        FW_NO_FILE => ("no file", COLOR_YELLOW),
        FW_BAD => ("bad RBL", COLOR_RED),
        FW_ERROR => ("error", COLOR_RED),
        _ if info.sd_ok => ("need FAT32", COLOR_YELLOW),
        _ => ("--", COLOR_RED),
    };
    lcd.show_string(110, row_y(4), fw_txt, fw_col, COLOR_BLACK);

    // RGB LED (动态, 本页 KEY1 控制)
    show_led_row(lcd, row_y(5), led_on);

    // IMU 遥测开关 (IMU 页 KEY1 控制)
    lcd.show_string(12, row_y(6), "Telemetry:", COLOR_CYAN, COLOR_BLACK);
    if IMU_TELEMETRY_ENABLED.load(Ordering::Relaxed) {
        lcd.show_string(110, row_y(6), "ON 115200", COLOR_GREEN, COLOR_BLACK);
    } else {
        lcd.show_string(110, row_y(6), "OFF", COLOR_YELLOW, COLOR_BLACK);
    }

    // 复位源标志 (紧凑显示)
    lcd.show_string(12, row_y(7), "Reset   :", COLOR_CYAN, COLOR_BLACK);
    let f = BOOT_RESET_FLAGS.load(Ordering::Relaxed);
    let mut rb = LineBuf::new();
    let _ = core::fmt::write(&mut rb, format_args!("0x{:02X}", f));
    for (bit, name) in [
        (0u32, " PIN"),
        (1, " BOR"),
        (2, " SFT"),
        (3, " IWDG"),
        (4, " WWDG"),
        (5, " LPWR"),
    ] {
        if f & (1 << bit) != 0 {
            let add = name.len();
            if rb.len + add <= 14 {
                let _ = core::fmt::write(&mut rb, format_args!("{}", name));
            }
        }
    }
    lcd.show_string(110, row_y(7), rb.as_str(), COLOR_YELLOW, COLOR_BLACK);
}

const NET_ROW_Y: [u16; 10] = [26, 44, 62, 80, 98, 116, 134, 152, 170, 188];

fn net_state_color(st: u8) -> u16 {
    match st {
        WIFI_ST_TCP | WIFI_ST_JOINED => COLOR_GREEN,
        WIFI_ST_READY | WIFI_ST_JOINING | WIFI_ST_NONE => COLOR_YELLOW,
        _ => COLOR_RED,
    }
}

fn show_fit(lcd: &mut Lcd, x: u16, y: u16, text: &str, max_chars: usize, color: u16) {
    let n = text.len().min(max_chars);
    lcd.show_string(x, y, &text[..n], color, COLOR_BLACK);
}

fn show_net_static_rows(lcd: &mut Lcd, cfg: &NodeConfig) {
    let mut ssid = LineBuf::new();
    if cfg.valid() {
        let _ = core::fmt::write(&mut ssid, format_args!("{:.21}", cfg.ssid_str()));
    } else {
        let _ = core::fmt::write(&mut ssid, format_args!("--"));
    }
    lcd.show_string(6, NET_ROW_Y[1], "SSID :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(64, NET_ROW_Y[1], ssid.as_str(), COLOR_YELLOW, COLOR_BLACK);

    let mut host = LineBuf::new();
    if cfg.valid() {
        let _ = core::fmt::write(
            &mut host,
            format_args!("{:.15}:{}", cfg.server_host_str(), cfg.server_port),
        );
    } else {
        let _ = core::fmt::write(&mut host, format_args!("--"));
    }
    lcd.show_string(6, NET_ROW_Y[4], "Host :", COLOR_CYAN, COLOR_BLACK);
    show_fit(lcd, 64, NET_ROW_Y[4], host.as_str(), 21, COLOR_YELLOW);
}

fn show_net_state(lcd: &mut Lcd) {
    let st = WIFI_STATE.load(Ordering::Relaxed);
    let mut v = LineBuf::new();
    if st == WIFI_ST_INIT_FAIL {
        let _ = core::fmt::write(
            &mut v,
            format_args!("INIT FAIL {}", WIFI_LAST_ERR.load(Ordering::Relaxed)),
        );
    } else {
        let txt = match st {
            WIFI_ST_NONE => "INIT...",
            WIFI_ST_READY => "WICED READY",
            WIFI_ST_JOINING => "JOINING...",
            WIFI_ST_JOINED => "WIFI JOINED",
            WIFI_ST_TCP => "TCP ONLINE",
            _ => "UNKNOWN",
        };
        let _ = core::fmt::write(&mut v, format_args!("{}", txt));
    }
    lcd.show_string(6, NET_ROW_Y[0], "WiFi :", COLOR_CYAN, COLOR_BLACK);
    show_fit(lcd, 64, NET_ROW_Y[0], v.as_str(), 21, net_state_color(st));
}

fn show_net_target(lcd: &mut Lcd) {
    let valid = NET_TARGET_VALID.load(Ordering::Relaxed);
    let is_v6 = NET_TARGET_IS_V6.load(Ordering::Relaxed);
    let mut v = LineBuf::new();
    let col;
    if valid {
        if is_v6 {
            let mut a = [0u8; 16];
            for i in 0..16 {
                a[i] = NET_TARGET_ADDR[i].load(Ordering::Relaxed);
            }
            let _ = core::fmt::write(&mut v, format_args!("{}", core::net::Ipv6Addr::from(a)));
            col = COLOR_GREEN;
        } else {
            let a = [
                NET_TARGET_ADDR[0].load(Ordering::Relaxed),
                NET_TARGET_ADDR[1].load(Ordering::Relaxed),
                NET_TARGET_ADDR[2].load(Ordering::Relaxed),
                NET_TARGET_ADDR[3].load(Ordering::Relaxed),
            ];
            let _ = core::fmt::write(&mut v, format_args!("{}", core::net::Ipv4Addr::from(a)));
            col = COLOR_YELLOW;
        }
    } else {
        let _ = core::fmt::write(&mut v, format_args!("resolving..."));
        col = COLOR_YELLOW;
    }
    lcd.show_string(6, NET_ROW_Y[5], "Target:", COLOR_CYAN, COLOR_BLACK);
    show_fit(lcd, 64, NET_ROW_Y[5], v.as_str(), 21, col);
}

fn show_net_local(lcd: &mut Lcd) {
    let mut v4 = LineBuf::new();
    if NET_IP_VALID.load(Ordering::Relaxed) {
        let _ = core::fmt::write(
            &mut v4,
            format_args!(
                "{}.{}.{}.{}",
                NET_LOCAL_IP[0].load(Ordering::Relaxed),
                NET_LOCAL_IP[1].load(Ordering::Relaxed),
                NET_LOCAL_IP[2].load(Ordering::Relaxed),
                NET_LOCAL_IP[3].load(Ordering::Relaxed),
            ),
        );
    } else {
        let _ = core::fmt::write(&mut v4, format_args!("--"));
    }
    lcd.show_string(6, NET_ROW_Y[2], "IPv4 :", COLOR_CYAN, COLOR_BLACK);
    show_fit(lcd, 64, NET_ROW_Y[2], v4.as_str(), 21, COLOR_YELLOW);

    let mut v6 = LineBuf::new();
    if NET_LOCAL_V6_VALID.load(Ordering::Relaxed) {
        let mut a = [0u8; 16];
        for i in 0..16 {
            a[i] = NET_LOCAL_V6[i].load(Ordering::Relaxed);
        }
        let _ = core::fmt::write(&mut v6, format_args!("{}", core::net::Ipv6Addr::from(a)));
    } else {
        let _ = core::fmt::write(&mut v6, format_args!("--"));
    }
    lcd.show_string(6, NET_ROW_Y[3], "IPv6 :", COLOR_CYAN, COLOR_BLACK);
    show_fit(lcd, 64, NET_ROW_Y[3], v6.as_str(), 21, COLOR_YELLOW);
}

fn show_net_mac(lcd: &mut Lcd) {
    let mut v = LineBuf::new();
    if WIFI_MAC_VALID.load(Ordering::Relaxed) {
        let _ = core::fmt::write(
            &mut v,
            format_args!(
                "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
                WIFI_MAC[0].load(Ordering::Relaxed),
                WIFI_MAC[1].load(Ordering::Relaxed),
                WIFI_MAC[2].load(Ordering::Relaxed),
                WIFI_MAC[3].load(Ordering::Relaxed),
                WIFI_MAC[4].load(Ordering::Relaxed),
                WIFI_MAC[5].load(Ordering::Relaxed),
            ),
        );
    } else {
        let _ = core::fmt::write(&mut v, format_args!("--"));
    }
    lcd.show_string(6, NET_ROW_Y[6], "MAC  :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(64, NET_ROW_Y[6], v.as_str(), COLOR_YELLOW, COLOR_BLACK);
}

fn show_net_sent(lcd: &mut Lcd) {
    let mut c = LineBuf::new();
    let _ = core::fmt::write(
        &mut c,
        format_args!("{}", NET_TX_COUNT.load(Ordering::Relaxed)),
    );
    lcd.show_string(6, NET_ROW_Y[7], "TX   :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(64, NET_ROW_Y[7], c.as_str(), COLOR_YELLOW, COLOR_BLACK);
}

fn show_net_time(lcd: &mut Lcd) {
    let src = TIME_SYNC_SRC.load(Ordering::Relaxed);
    let ntp = NET_NTP_STATE.load(Ordering::Relaxed);
    let (txt, col) = match src {
        net::TIME_SRC_NTP => match ntp {
            net::NTP_ST_OK => ("NTP SYNC OK", COLOR_GREEN),
            net::NTP_ST_SYNCING => ("NTP SYNC...", COLOR_YELLOW),
            net::NTP_ST_FAIL => ("NTP FAIL", COLOR_RED),
            _ => ("NTP WAIT", COLOR_YELLOW),
        },
        net::TIME_SRC_TCP => ("TCP TIME OK", COLOR_GREEN),
        _ => match ntp {
            net::NTP_ST_SYNCING => ("NTP SYNC...", COLOR_YELLOW),
            net::NTP_ST_FAIL => ("NTP FAIL", COLOR_RED),
            net::NTP_ST_WAIT => ("NTP WAIT", COLOR_YELLOW),
            _ => ("RTC ONLY", COLOR_YELLOW),
        },
    };
    lcd.show_string(6, NET_ROW_Y[8], "Time :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(64, NET_ROW_Y[8], txt, col, COLOR_BLACK);
}

fn show_net_ntp(lcd: &mut Lcd, cfg: &NodeConfig) {
    lcd.show_string(6, NET_ROW_Y[9], "NTP  :", COLOR_CYAN, COLOR_BLACK);
    let mut v = LineBuf::new();
    if NET_NTP_VALID.load(Ordering::Relaxed) {
        let src = match NET_NTP_SOURCE.load(Ordering::Relaxed) {
            net::NTP_SRC_CFG => "CFG ",
            net::NTP_SRC_DHCP => "DHCP ",
            net::NTP_SRC_DEFAULT => "DEF ",
            _ => "",
        };
        let mut a = [0u8; 16];
        for i in 0..16 {
            a[i] = NET_NTP_ADDR[i].load(Ordering::Relaxed);
        }
        if NET_NTP_IS_V6.load(Ordering::Relaxed) {
            let _ = core::fmt::write(&mut v, format_args!("{}{}", src, core::net::Ipv6Addr::from(a)));
        } else {
            let _ = core::fmt::write(
                &mut v,
                format_args!(
                    "{}{}.{}.{}.{}",
                    src, a[0], a[1], a[2], a[3]
                ),
            );
        }
        show_fit(lcd, 64, NET_ROW_Y[9], v.as_str(), 21, COLOR_YELLOW);
    } else if cfg.valid() && !cfg.ntp_server_str().is_empty() {
        let _ = core::fmt::write(&mut v, format_args!("CFG {:.16}", cfg.ntp_server_str()));
        show_fit(lcd, 64, NET_ROW_Y[9], v.as_str(), 21, COLOR_YELLOW);
    } else {
        lcd.show_string(64, NET_ROW_Y[9], "--", COLOR_YELLOW, COLOR_BLACK);
    }
}

/// 页面 3: 网络 / 时间同步状态
fn draw_net_page(lcd: &mut Lcd, cfg: &NodeConfig) {
    show_net_static_rows(lcd, cfg);
    update_net_dynamic(lcd, cfg);
}

/// 页面 3 动态刷新 (状态/地址/目标/MAC/发送计数/时间/NTP)
fn update_net_dynamic(lcd: &mut Lcd, cfg: &NodeConfig) {
    show_net_state(lcd);
    show_net_target(lcd);
    show_net_local(lcd);
    show_net_mac(lcd);
    show_net_sent(lcd);
    show_net_time(lcd);
    show_net_ntp(lcd, cfg);
}

const DIAG_ROW_Y: [u16; 10] = [26, 44, 62, 80, 98, 116, 134, 152, 170, 188];

fn draw_diag_page(lcd: &mut Lcd) {
    let labels: [&str; 10] = [
        "AHT T   :",
        "AHT RH  :",
        "AP ALS  :",
        "AP PS   :",
        "AP IR   :",
        "ADC VREF:",
        "ADC TS  :",
        "DAC     :",
        "TIM4 1Hz:",
        "RNG     :",
    ];
    for (i, lab) in labels.iter().enumerate() {
        lcd.show_string(12, DIAG_ROW_Y[i], lab, COLOR_CYAN, COLOR_BLACK);
    }
    update_diag_dynamic(lcd);
}

fn update_diag_dynamic(lcd: &mut Lcd) {
    let mut v = LineBuf::new();
    if AHT_VALID.load(Ordering::Relaxed) {
        let t = AHT_TEMP_TENTHS.load(Ordering::Relaxed);
        let (sign, at) = if t < 0 { ("-", -t) } else { (" ", t) };
        let _ = core::fmt::write(&mut v, format_args!("{}{}.{} C", sign, at / 10, at % 10));
        lcd.show_string(120, DIAG_ROW_Y[0], v.as_str(), COLOR_YELLOW, COLOR_BLACK);
    } else {
        lcd.show_string(120, DIAG_ROW_Y[0], "--", COLOR_RED, COLOR_BLACK);
    }

    let mut v = LineBuf::new();
    if AHT_VALID.load(Ordering::Relaxed) {
        let h = AHT_HUM_TENTHS.load(Ordering::Relaxed);
        let _ = core::fmt::write(&mut v, format_args!("{}.{} %", h / 10, h % 10));
        lcd.show_string(120, DIAG_ROW_Y[1], v.as_str(), COLOR_YELLOW, COLOR_BLACK);
    } else {
        lcd.show_string(120, DIAG_ROW_Y[1], "--", COLOR_RED, COLOR_BLACK);
    }

    if AP_VALID.load(Ordering::Relaxed) {
        let vals = [
            AP_ALS.load(Ordering::Relaxed),
            AP_PS.load(Ordering::Relaxed),
            AP_IR.load(Ordering::Relaxed),
        ];
        for (i, val) in vals.iter().enumerate() {
            let mut b = LineBuf::new();
            let _ = core::fmt::write(&mut b, format_args!("{:>6}", val));
            lcd.show_string(120, DIAG_ROW_Y[2 + i], b.as_str(), COLOR_YELLOW, COLOR_BLACK);
        }
    } else {
        for y in [DIAG_ROW_Y[2], DIAG_ROW_Y[3], DIAG_ROW_Y[4]] {
            lcd.show_string(120, y, "--", COLOR_RED, COLOR_BLACK);
        }
    }

    // VREFINT: 约 1.2V -> 用 3.3V 参考换算 mV
    let vr = ADC_VREF_RAW.load(Ordering::Relaxed);
    let vref_mv = (vr * 3300 + 2047) / 4095;
    let mut b = LineBuf::new();
    let _ = core::fmt::write(
        &mut b,
        format_args!("{:>4} {}mV", vr, vref_mv),
    );
    lcd.show_string(120, DIAG_ROW_Y[5], b.as_str(), COLOR_YELLOW, COLOR_BLACK);

    // 内部温度传感器通道原始值与电压
    let tr = ADC_TEMP_RAW.load(Ordering::Relaxed);
    let tsense_mv = (tr * 3300 + 2047) / 4095;
    let mut b = LineBuf::new();
    let _ = core::fmt::write(&mut b, format_args!("r{} {}mV", tr, tsense_mv));
    lcd.show_string(120, DIAG_ROW_Y[6], b.as_str(), COLOR_YELLOW, COLOR_BLACK);

    // DAC (诊断页 KEY1 控制开关)
    if DAC_ENABLED.load(Ordering::Relaxed) {
        let d = DAC_LAST.load(Ordering::Relaxed);
        let d_mv = (d * 3300 + 2047) / 4095;
        let mut b = LineBuf::new();
        let _ = core::fmt::write(&mut b, format_args!("{:>4} {}mV", d, d_mv));
        lcd.show_string(120, DIAG_ROW_Y[7], b.as_str(), COLOR_YELLOW, COLOR_BLACK);
    } else {
        lcd.show_string(120, DIAG_ROW_Y[7], "OFF", COLOR_YELLOW, COLOR_BLACK);
    }

    // TIM4 1Hz 中断计数
    let mut b = LineBuf::new();
    let _ = core::fmt::write(&mut b, format_args!("{}", TIM4_TICKS.load(Ordering::Relaxed)));
    lcd.show_string(120, DIAG_ROW_Y[8], b.as_str(), COLOR_GREEN, COLOR_BLACK);

    // RNG
    let mut b = LineBuf::new();
    let _ = core::fmt::write(&mut b, format_args!("{:08X}", RNG_LAST.load(Ordering::Relaxed)));
    lcd.show_string(120, DIAG_ROW_Y[9], b.as_str(), COLOR_YELLOW, COLOR_BLACK);
}

const IR_ROW_Y: [u16; 8] = [34, 55, 76, 97, 118, 139, 160, 181];

fn draw_ir_page(lcd: &mut Lcd) {
    lcd.show_string(12, IR_ROW_Y[0], "Remote  :", COLOR_CYAN, COLOR_BLACK);
    let hold = IR_HOLD.load(Ordering::Relaxed);
    lcd.fill_rect(120, IR_ROW_Y[0], 232, IR_ROW_Y[0] + 15, COLOR_BLACK);
    lcd.show_string(
        120,
        IR_ROW_Y[0],
        if hold { "HOLD (WK)" } else { "NEC 38kHz" },
        COLOR_YELLOW,
        COLOR_BLACK,
    );
    lcd.show_string(12, IR_ROW_Y[1], "Address :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(12, IR_ROW_Y[2], "Key Code:", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(12, IR_ROW_Y[3], "NEC Cmd :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(12, IR_ROW_Y[4], "Symbol  :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(12, IR_ROW_Y[5], "Repeat  :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(12, IR_ROW_Y[6], "Frames  :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(12, IR_ROW_Y[7], "Mapping :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(120, IR_ROW_Y[7], "VOL=+/ 1-8=PG", COLOR_YELLOW, COLOR_BLACK);
    update_ir_dynamic(lcd);
}

fn update_ir_dynamic(lcd: &mut Lcd) {
    let st = ir::status();
    if !st.seen {
        lcd.show_string(120, IR_ROW_Y[1], "--", COLOR_YELLOW, COLOR_BLACK);
        lcd.show_string(120, IR_ROW_Y[2], "--", COLOR_YELLOW, COLOR_BLACK);
        lcd.show_string(120, IR_ROW_Y[3], "--", COLOR_YELLOW, COLOR_BLACK);
        lcd.show_string(120, IR_ROW_Y[4], "--", COLOR_YELLOW, COLOR_BLACK);
        lcd.show_string(120, IR_ROW_Y[5], "--", COLOR_YELLOW, COLOR_BLACK);
        lcd.show_string(120, IR_ROW_Y[6], "0", COLOR_YELLOW, COLOR_BLACK);
        return;
    }
    let mut b = LineBuf::new();
    let _ = core::fmt::write(&mut b, format_args!("0x{:02X}", st.addr));
    lcd.show_string(120, IR_ROW_Y[1], b.as_str(), COLOR_YELLOW, COLOR_BLACK);

    let mut b = LineBuf::new();
    let _ = core::fmt::write(&mut b, format_args!("{} 0x{:02X}", st.key, st.key));
    lcd.show_string(120, IR_ROW_Y[2], b.as_str(), COLOR_GREEN, COLOR_BLACK);

    let mut b = LineBuf::new();
    let _ = core::fmt::write(&mut b, format_args!("0x{:02X} ({})", st.nec_cmd, st.nec_cmd));
    lcd.show_string(120, IR_ROW_Y[3], b.as_str(), COLOR_YELLOW, COLOR_BLACK);

    lcd.show_string(120, IR_ROW_Y[4], st.symbol, COLOR_GREEN, COLOR_BLACK);

    let mut b = LineBuf::new();
    let _ = core::fmt::write(&mut b, format_args!("{}", st.repeat));
    lcd.show_string(120, IR_ROW_Y[5], b.as_str(), COLOR_YELLOW, COLOR_BLACK);

    let mut b = LineBuf::new();
    let _ = core::fmt::write(&mut b, format_args!("{}", st.total));
    lcd.show_string(120, IR_ROW_Y[6], b.as_str(), COLOR_YELLOW, COLOR_BLACK);
}

/// 页面 5: 蜂鸣器实验 (默认静音; 仅本页按遥控器 PLAY 短响 120ms)
fn draw_buzz_page(lcd: &mut Lcd) {
    const Y: [u16; 8] = [32, 53, 74, 95, 116, 137, 158, 179];
    lcd.show_string(8, Y[0], "Buzzer  :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(96, Y[0], "PB2 active hi", COLOR_YELLOW, COLOR_BLACK);
    lcd.show_string(8, Y[1], "Default :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(96, Y[1], "OFF (muted)", COLOR_GREEN, COLOR_BLACK);
    lcd.show_string(8, Y[2], "K1      :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(96, Y[2], "Beep 120 ms", COLOR_YELLOW, COLOR_BLACK);
    lcd.show_string(8, Y[3], "WK_UP   :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(96, Y[3], "Beep 500 ms", COLOR_YELLOW, COLOR_BLACK);
    lcd.show_string(8, Y[4], "IR PLAY :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(96, Y[4], "Beep 120 ms", COLOR_YELLOW, COLOR_BLACK);
    lcd.show_string(8, Y[5], "Retrig  :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(96, Y[5], "ignored on", COLOR_YELLOW, COLOR_BLACK);
    lcd.show_string(8, Y[6], "Page    :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(96, Y[6], "this page only", COLOR_YELLOW, COLOR_BLACK);
    lcd.show_string(8, Y[7], "Safe    :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(96, Y[7], "no auto beep", COLOR_GREEN, COLOR_BLACK);
}

const ZH_ROW_Y: [u16; 8] = [28, 50, 72, 94, 116, 138, 160, 182];

/// 页面 7: 汉字显示实验 (UTF-8 / Unicode 16x16 点阵)
fn draw_zh_page(lcd: &mut Lcd) {
    let style = ZH_STYLE.load(Ordering::Relaxed);
    let sample = ZH_SAMPLE.load(Ordering::Relaxed) & 1;
    let c1 = if style == 0 { COLOR_YELLOW } else { COLOR_MAGENTA };
    let c2 = if style == 0 { COLOR_CYAN } else { COLOR_GREEN };
    lcd.show_string(8, ZH_ROW_Y[0], "Chinese Font Demo", c1, COLOR_BLACK);
    lcd.show_string(8, ZH_ROW_Y[1], "UTF-8 Unicode 16x16", c2, COLOR_BLACK);
    let (font_txt, font_col) = if font_zh::ready() {
        ("Font: OK", COLOR_GREEN)
    } else {
        ("Font: MISSING", COLOR_RED)
    };
    lcd.show_string(8, ZH_ROW_Y[2], font_txt, font_col, COLOR_BLACK);
    if sample == 0 {
        lcd.show_string(8, ZH_ROW_Y[3], "正点原子 潘多拉", COLOR_GREEN, COLOR_BLACK);
        lcd.show_string(8, ZH_ROW_Y[4], "STM32L475VE 开发板", COLOR_WHITE, COLOR_BLACK);
        lcd.show_string(8, ZH_ROW_Y[5], "你好，世界！", COLOR_MAGENTA, COLOR_BLACK);
        lcd.show_string(8, ZH_ROW_Y[6], "汉字显示测试 16x16", COLOR_CYAN, COLOR_BLACK);
    } else {
        lcd.show_string(8, ZH_ROW_Y[3], "嵌入式系统开发", COLOR_GREEN, COLOR_BLACK);
        lcd.show_string(8, ZH_ROW_Y[4], "潘多拉物联网节点", COLOR_WHITE, COLOR_BLACK);
        lcd.show_string(8, ZH_ROW_Y[5], "中文点阵字库", COLOR_MAGENTA, COLOR_BLACK);
        lcd.show_string(8, ZH_ROW_Y[6], "UTF-8 编码测试", COLOR_CYAN, COLOR_BLACK);
    }
    lcd.show_string(
        8,
        ZH_ROW_Y[7],
        if style == 0 { "Style: Default" } else { "Style: Highlight" },
        COLOR_YELLOW,
        COLOR_BLACK,
    );
}

/// 页面 8: 图片显示实验占位画面 (实际 BMP/JPEG 由主循环异步从 TF 卡读取并满屏绘制)
fn draw_img_page_wait(lcd: &mut Lcd) {
    let idx = IMG_INDEX.load(Ordering::Relaxed) as usize % IMG_PATHS.len();
    lcd.show_string(8, 44, "Image Display Demo", COLOR_YELLOW, COLOR_BLACK);
    lcd.show_string(8, 74, "Reading TF picture...", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 104, IMG_PATHS[idx], COLOR_WHITE, COLOR_BLACK);
    lcd.show_string(8, 134, "240x240 BMP/JPEG", COLOR_YELLOW, COLOR_BLACK);
    lcd.show_string(8, 164, "K1:Next  WK_UP:Prev", COLOR_GREEN, COLOR_BLACK);
}

fn audio_time_str(frames: u32) -> LineBuf {
    let secs = frames / 44_100;
    let mut lb = LineBuf::new();
    let _ = core::fmt::write(&mut lb, format_args!("{:02}:{:02}", secs / 60, secs % 60));
    lb
}

fn draw_play_dynamic(lcd: &mut Lcd) {
    let state = audio::state();
    let track = audio::track() as usize;
    let track_total = audio::track_total() as usize;
    let pos = audio::pos_frames();
    let total = audio::total_frames();
    let (st_txt, st_col) = match state {
        audio::STATE_PLAYING => ("Playing", COLOR_GREEN),
        audio::STATE_PAUSED => ("Paused", COLOR_YELLOW),
        audio::STATE_ERROR => ("Error", COLOR_RED),
        _ => ("Stopped", COLOR_WHITE),
    };
    lcd.fill_rect(72, 52, 232, 67, COLOR_BLACK);
    let mut nb = LineBuf::new();
    if track < audio::TRACK_COUNT {
        let _ = core::fmt::write(
            &mut nb,
            format_args!("{} {}/{}", audio::TRACK_NAMES[track], track + 1, track_total.max(1)),
        );
    } else {
        let _ = core::fmt::write(
            &mut nb,
            format_args!(
                "REC{:03}.WAV {}/{}",
                audio::track_rec_num(),
                track + 1,
                track_total.max(1)
            ),
        );
    }
    lcd.show_string(72, 52, nb.as_str(), COLOR_WHITE, COLOR_BLACK);
    lcd.fill_rect(72, 73, 232, 88, COLOR_BLACK);
    lcd.show_string(72, 73, st_txt, st_col, COLOR_BLACK);
    lcd.fill_rect(72, 94, 232, 109, COLOR_BLACK);
    let mut lb = LineBuf::new();
    let _ = core::fmt::write(&mut lb, format_args!("{}", audio_time_str(pos).as_str()));
    let _ = core::fmt::write(&mut lb, format_args!("/{}", audio_time_str(total).as_str()));
    lcd.show_string(72, 94, lb.as_str(), COLOR_CYAN, COLOR_BLACK);
}

fn draw_play_page(lcd: &mut Lcd) {
    lcd.show_string(8, 30, "Audio Player (Exp 30)", COLOR_YELLOW, COLOR_BLACK);
    lcd.show_string(8, 52, "Track:", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 73, "State:", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 94, "Time :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 115, "Format: WAV 16bit", COLOR_WHITE, COLOR_BLACK);
    lcd.show_string(8, 136, "Rate  : 44.1kHz Stereo", COLOR_WHITE, COLOR_BLACK);
    lcd.show_string(8, 157, "Output: ES8388 HP OUT1", COLOR_WHITE, COLOR_BLACK);
    draw_play_volume(lcd);
    draw_play_dynamic(lcd);
}

fn draw_rec_dynamic(lcd: &mut Lcd) {
    let state = audio::state();
    let bytes = audio::rec_bytes();
    let idx = audio::rec_index();
    let (st_txt, st_col) = match state {
        audio::STATE_RECORDING => ("Recording", COLOR_RED),
        audio::STATE_SAVED => ("Saved", COLOR_GREEN),
        audio::STATE_ERROR => ("Error", COLOR_RED),
        audio::STATE_PLAYING | audio::STATE_PAUSED => ("Audio busy", COLOR_YELLOW),
        _ => ("Idle", COLOR_WHITE),
    };
    lcd.fill_rect(72, 52, 232, 67, COLOR_BLACK);
    if state == audio::STATE_ERROR {
        let mut eb = LineBuf::new();
        let _ = core::fmt::write(&mut eb, format_args!("{} (code {})", st_txt, audio::last_error()));
        lcd.show_string(72, 52, eb.as_str(), st_col, COLOR_BLACK);
    } else {
        lcd.show_string(72, 52, st_txt, st_col, COLOR_BLACK);
    }
    lcd.fill_rect(72, 73, 232, 88, COLOR_BLACK);
    let mut lb = LineBuf::new();
    if idx > 0 {
        let _ = core::fmt::write(&mut lb, format_args!("AUDIO/REC{:03}.WAV", idx));
        lcd.show_string(72, 73, lb.as_str(), COLOR_WHITE, COLOR_BLACK);
    } else {
        lcd.show_string(72, 73, "(no recording)", COLOR_WHITE, COLOR_BLACK);
    }
    lcd.fill_rect(72, 94, 232, 109, COLOR_BLACK);
    let secs = bytes / 176_400;
    let mut tb = LineBuf::new();
    let _ = core::fmt::write(&mut tb, format_args!("{:02}:{:02}", secs / 60, secs % 60));
    lcd.show_string(72, 94, tb.as_str(), COLOR_CYAN, COLOR_BLACK);
    lcd.fill_rect(72, 115, 232, 130, COLOR_BLACK);
    let mut sb = LineBuf::new();
    let _ = core::fmt::write(&mut sb, format_args!("{} bytes", bytes));
    lcd.show_string(72, 115, sb.as_str(), COLOR_WHITE, COLOR_BLACK);
}

fn draw_rec_page(lcd: &mut Lcd) {
    lcd.show_string(8, 30, "Voice Recorder (Exp 31)", COLOR_YELLOW, COLOR_BLACK);
    lcd.show_string(8, 52, "State:", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 73, "File :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 94, "Time :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 115, "Size :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 136, "Format: WAV 16bit 44.1k", COLOR_WHITE, COLOR_BLACK);
    lcd.show_string(8, 157, "Input : onboard MIC", COLOR_WHITE, COLOR_BLACK);
    lcd.show_string(8, 178, "Max   : 120 seconds", COLOR_GREEN, COLOR_BLACK);
    draw_rec_dynamic(lcd);
}

fn draw_page(lcd: &mut Lcd, page: u8, info: &SysInfo, cfg: &NodeConfig, led_on: bool) {
    // 清除内容区 (标题栏与页脚之间 y24..205)
    lcd.fill_rect(0, 24, LCD_WIDTH - 1, 205, COLOR_BLACK);
    match page {
        PAGE_IMU => draw_imu_page_static(lcd, info.imu_ok, info.sd_ok),
        PAGE_SYS => draw_sys_page(lcd, info, led_on),
        PAGE_NET => draw_net_page(lcd, cfg),
        PAGE_DIAG => draw_diag_page(lcd),
        PAGE_IR => draw_ir_page(lcd),
        PAGE_BUZZ => draw_buzz_page(lcd),
        PAGE_ZH => draw_zh_page(lcd),
        PAGE_IMG => draw_img_page_wait(lcd),
        PAGE_PLAY => draw_play_page(lcd),
        PAGE_REC => draw_rec_page(lcd),
        _ => {}
    }
}

/// 比较 TF 卡文件 [skip, skip+len) 与 W25Q128 的 wifi_image 分区
/// Ok(true)=完全相同, Ok(false)=有差异, Err=读卡/读 Flash 失败
fn flash_matches_file(
    flash: &mut W25q128,
    fs: &Fat32,
    sd: &mut SdCard,
    file: fat32::FileEntry,
    skip: u32,
    len: u32,
) -> Result<bool, ()> {
    let mut off = 0u32;
    let mut diff = false;
    let mut fbuf = [0u8; 256];
    let ok = fs.stream_file(sd, file, skip, |chunk| {
        if off >= len {
            return true;
        }
        let remaining = (len - off) as usize;
        let use_len = chunk.len().min(remaining);
        let mut i = 0usize;
        while i < use_len {
            let n = (use_len - i).min(256);
            flash.read(wiced::WIFI_IMG_FLASH_ADDR + off, &mut fbuf[..n]);
            if fbuf[..n] != chunk[i..i + n] {
                diff = true;
                return false;
            }
            off += n as u32;
            i += n;
        }
        true
    });
    if diff {
        Ok(false)
    } else if !ok || off != len {
        Err(())
    } else {
        Ok(true)
    }
}

/// 把 TF 卡文件 [skip, skip+len) 写入 W25Q128 指定 Flash 分区
fn flash_write_file(
    flash: &mut W25q128,
    fs: &Fat32,
    sd: &mut SdCard,
    file: fat32::FileEntry,
    skip: u32,
    len: u32,
    base: u32,
) -> bool {
    let mut a = 0u32;
    while a < len {
        flash.erase_sector(base + a);
        flash.wait_ready();
        a += 4096;
    }

    let mut pbuf = [0u8; 256];
    let mut plen = 0usize;
    let mut woff = 0u32;
    let ok = fs.stream_file(sd, file, skip, |chunk| {
        if woff >= len {
            return true;
        }
        let remaining = (len - woff) as usize - plen;
        let use_len = chunk.len().min(remaining);
        let mut i = 0usize;
        while i < use_len {
            let take = (256 - plen).min(use_len - i);
            pbuf[plen..plen + take].copy_from_slice(&chunk[i..i + take]);
            plen += take;
            i += take;
            if plen == 256 {
                flash.write(base + woff, &pbuf);
                flash.wait_ready();
                woff += 256;
                plen = 0;
            }
        }
        true
    });
    if ok && plen > 0 {
        flash.write(base + woff, &pbuf[..plen]);
        flash.wait_ready();
        woff += plen as u32;
    }
    ok && woff == len
}

/// 卡插入/启动时: 读取 MBR、挂载 FAT32、加载 pandora.cfg、按需刷写 WiFi 固件
fn handle_sd_mounted(
    sd: &mut SdCard,
    flash: &mut W25q128,
    info: &mut SysInfo,
    cfg: &mut NodeConfig,
) {
    info.cfg_ok = false;
    info.fw_status = FW_UNKNOWN;
    let mut blk = [0u8; 512];
    if !sd.read_block(0, &mut blk) {
        defmt::error!("TF: read sector 0 failed");
        info.sd_ok = false;
        return;
    }
    info.sd_ok = true;
    info.sd_type = sd.card_type;
    info.sd_sectors = sd.sector_count;
    let sig = u16::from_le_bytes([blk[510], blk[511]]);
    defmt::info!(
        "TF mounted: type={=u8:#x}, sectors={}, mbr_sig={=u16:#x}",
        info.sd_type,
        info.sd_sectors,
        sig
    );

    let Some(fs) = Fat32::mount(sd) else {
        defmt::warn!("TF: FAT32 mount failed (not FAT32 or read error)");
        return;
    };

    // 配置文件
    if let Some(f) = fs.find_file(sd, "pandora.cfg") {
        let mut cbuf = [0u8; 512];
        if let Some(n) = fs.read_file_into(sd, f, &mut cbuf) {
            if cfg.load(&cbuf[..n]) {
                info.cfg_ok = true;
                defmt::info!(
                    "TF cfg OK: ssid={} pass_len={} host={} port={}",
                    cfg.ssid_str(),
                    cfg.pass_len as u32,
                    cfg.server_host_str(),
                    cfg.server_port
                );
            } else {
                defmt::warn!("TF cfg: parse failed");
            }
        } else {
            defmt::warn!("TF cfg: read failed");
        }
    } else {
        defmt::warn!("TF cfg: pandora.cfg not found");
    }

    // Unicode 16x16 中文字库: SYSTEM/FONT/FONT16_U.BIN -> W25Q128 0x200000 (1MB 分区)
    {
        let font_file = fs.find_path(sd, "SYSTEM/FONT/FONT16_U.BIN");
        match font_file {
            None => {
                defmt::warn!("TF font: SYSTEM/FONT/FONT16_U.BIN not found");
            }
            Some(ff) => {
                let mut hdr = [0u8; 32];
                if fs.read_file_into(sd, ff, &mut hdr) != Some(32)
                    || !font_zh::validate_header(&hdr, ff.size)
                {
                    defmt::warn!("TF font: invalid PFNT header/size={}", ff.size);
                } else {
                    let glyph_count = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
                    let glyph_offset = u32::from_le_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);
                    let total = glyph_offset + glyph_count * 32;
                    let mut fhdr = [0u8; 32];
                    flash.read(font_zh::FONT_FLASH_ADDR, &mut fhdr);
                    if fhdr == hdr {
                        defmt::info!("TF font: W25Q128 @0x200000 already up-to-date");
                    } else {
                        defmt::info!("TF font: flashing {} bytes to W25Q128 @0x200000...", total);
                        if flash_write_file(flash, &fs, sd, ff, 0, total, font_zh::FONT_FLASH_ADDR) {
                            let mut vh = [0u8; 32];
                            flash.read(font_zh::FONT_FLASH_ADDR, &mut vh);
                            if vh == hdr {
                                defmt::info!("TF font: flash verify OK");
                            } else {
                                defmt::error!("TF font: flash verify mismatch");
                            }
                        } else {
                            defmt::error!("TF font: write failed");
                        }
                    }
                }
            }
        }
        defmt::info!("font_zh probe -> ready={}", font_zh::probe());
    }

    // WiFi 固件镜像 (支持长文件名 wifi_image_1.0.rbl 和 8.3 短名 wifi_img.rbl)
    let file = fs
        .find_file(sd, "wifi_image_1.0.rbl")
        .or_else(|| fs.find_file(sd, "wifi_img.rbl"));
    let Some(file) = file else {
        info.fw_status = FW_NO_FILE;
        defmt::warn!("TF FW: wifi_image_1.0.rbl not found");
        return;
    };
    let img_size = wiced::WIFI_IMG_SIZE;
    if file.size < 96 + img_size {
        info.fw_status = FW_BAD;
        defmt::error!("TF FW: file too small ({})", file.size);
        return;
    }
    let mut hdr = [0u8; 96];
    let hn = fs.read_file_into(sd, file, &mut hdr).unwrap_or(0);
    let raw_size = u32::from_le_bytes([hdr[84], hdr[85], hdr[86], hdr[87]]);
    if hn < 96 || &hdr[0..4] != b"RBL\0" || raw_size != img_size {
        info.fw_status = FW_BAD;
        defmt::error!(
            "TF FW: bad RBL header magic={=[u8]:#x} raw_size={}",
            &hdr[0..4],
            raw_size
        );
        return;
    }

    match flash_matches_file(flash, &fs, sd, file, 96, img_size) {
        Ok(true) => {
            info.fw_status = FW_UP_TO_DATE;
            defmt::info!("TF FW: W25Q128 @0x180000 already up-to-date");
        }
        Ok(false) => {
            defmt::info!("TF FW: flashing {} bytes to W25Q128 @0x180000...", img_size);
            if !flash_write_file(flash, &fs, sd, file, 96, img_size, wiced::WIFI_IMG_FLASH_ADDR) {
                info.fw_status = FW_ERROR;
                defmt::error!("TF FW: write failed");
                return;
            }
            match flash_matches_file(flash, &fs, sd, file, 96, img_size) {
                Ok(true) => {
                    info.fw_status = FW_FLASHED;
                    defmt::info!("TF FW: flash + verify OK");
                }
                _ => {
                    info.fw_status = FW_ERROR;
                    defmt::error!("TF FW: verify failed");
                }
            }
        }
        Err(()) => {
            info.fw_status = FW_ERROR;
            defmt::error!("TF FW: compare failed");
        }
    }
}

fn refresh_sd_ui(lcd: &mut Lcd, page: u8, info: &SysInfo, cfg: &NodeConfig, led_on: bool) {
    match page {
        PAGE_IMU => show_tf_imu(lcd, info.sd_ok),
        PAGE_SYS => draw_page(lcd, PAGE_SYS, info, cfg, led_on),
        PAGE_NET => draw_page(lcd, PAGE_NET, info, cfg, led_on),
        _ => {}
    }
}

async fn show_image_page(
    lcd: &mut Lcd,
    sd_mutex: &'static SdMutex,
    rtc: &RtcTimeProvider,
    page: u8,
) -> bool {
    let idx = IMG_INDEX.load(Ordering::Relaxed) as usize % IMG_PATHS.len();
    let path = IMG_PATHS[idx];
    let ok = {
        let mut sd = sd_mutex.lock().await;
        picture::draw_image(&mut sd, lcd, path)
    };
    draw_header(lcd, page, rtc);
    draw_footer(lcd, page);
    if !ok {
        lcd.fill_rect(0, 24, LCD_WIDTH - 1, 205, COLOR_BLACK);
        lcd.show_string(12, 62, "Image display failed", COLOR_RED, COLOR_BLACK);
        lcd.show_string(12, 92, path, COLOR_YELLOW, COLOR_BLACK);
        lcd.show_string(12, 122, "Check TF card / PICTURE", COLOR_CYAN, COLOR_BLACK);
        draw_footer(lcd, page);
    }
    ok
}

#[embassy_executor::main]
async fn main(sp: Spawner) {
    {
        let csr = embassy_stm32::pac::RCC.csr().read();
        let flags = (csr.pinrstf() as u32)
            | ((csr.borrstf() as u32) << 1)
            | ((csr.sftrstf() as u32) << 2)
            | ((csr.iwdgrstf() as u32) << 3)
            | ((csr.wwdgrstf() as u32) << 4)
            | ((csr.lpwrrstf() as u32) << 5);
        BOOT_RESET_FLAGS.store(flags, Ordering::Relaxed);
        defmt::info!(
            "RESET flags: pin={} bor={} sft={} iwdg={} wwdg={} lpwrrst={}",
            csr.pinrstf(),
            csr.borrstf(),
            csr.sftrstf(),
            csr.iwdgrstf(),
            csr.wwdgrstf(),
            csr.lpwrrstf()
        );
        embassy_stm32::pac::RCC.csr().modify(|w| w.set_rmvf(true));
    }
    defmt::info!("Pandora IoT firmware booting");

    // 时钟: 板载 8MHz 晶振 -> PLL(8MHz/1*20/2) -> 80MHz SYSCLK
    let mut config = embassy_stm32::Config::default();
    config.rcc = RccConfig {
        hse: Some(Hse {
            freq: Hertz(8_000_000),
            mode: HseMode::Oscillator,
        }),
        sys: Sysclk::PLL1_R,
        pll: Some(Pll {
            source: PllSource::HSE,
            prediv: PllPreDiv::DIV2, // 8MHz / 2 = 4MHz (PLL1/SAI 共用 PLLM)
            mul: PllMul::MUL40,
            divp: None,
            divq: Some(PllQDiv::DIV4), // VCO 160MHz / 4 = 40MHz -> SDMMC1 内核时钟
            divr: Some(PllRDiv::DIV2),
        }),
        ls: LsConfig::default_lse(), // LSE 32.768kHz 供 RTC
        // PLLSAI1: 4MHz * 48 = 192MHz, Q=/4 -> 48MHz 供 USB/SDMMC/RNG
        pllsai1: Some(Pll {
            source: PllSource::HSE,
            prediv: PllPreDiv::DIV2,
            mul: PllMul::MUL48,
            divp: None,
            divq: Some(PllQDiv::DIV4),
            divr: None,
        }),
        // PLLSAI2: 4MHz * 79 = 316MHz, P=/7 -> 45.142857MHz 供 SAI1
        pllsai2: Some(Pll {
            source: PllSource::HSE,
            prediv: PllPreDiv::DIV2,
            mul: PllMul::MUL79,
            divp: Some(PllPDiv::DIV7),
            divq: None,
            divr: None,
        }),
        ..RccConfig::new()
    };
    // USB OTG FS/SDMMC/RNG 的 48MHz 时钟选择 PLLSAI1_Q
    config.rcc.mux.clk48sel = embassy_stm32::rcc::mux::Clk48sel::PLLSAI1_Q;
    // ADC 内核时钟选择 SYSCLK (80MHz, ADC 内部再分频)
    config.rcc.mux.adcsel = embassy_stm32::rcc::mux::Adcsel::SYS;
    // SAI1 音频时钟选择 PLLSAI2_P
    config.rcc.mux.sai1sel = embassy_stm32::rcc::mux::Sai1sel::PLLSAI2_P;
    let p = embassy_stm32::init(config);

    // RNG 硬件随机数: 生成 TCP 随机种子并打印样例
    let mut rng = Rng::new(p.RNG, RngIrqs);
    let rng_seed = rng.next_u64();
    let rng_sample = rng.next_u32();
    defmt::info!("RNG: seed={=u64:#x} sample={=u32:#x}", rng_seed, rng_sample);

    // RTC: LSE 时钟, 内部保存 UTC; 首次上电设占位时间, 之后复位保持走时,
    // 联网后由桌面端通过 TCP $TIME,<unix_utc> 校准
    let (mut rtc, rtc_time) = Rtc::new(p.RTC, Default::default());
    let need_set = match rtc_time.now() {
        Ok(dt) => dt.year() < 2024,
        Err(_) => true,
    };
    if need_set {
        if let Ok(dt) = DateTime::from(2026, 12, 20, DayOfWeek::Sunday, 12, 0, 0, 0) {
            let _ = rtc.set_datetime(dt);
        }
    }
    if let Ok(dt) = rtc_time.now() {
        defmt::info!(
            "RTC UTC: {=u16}-{=u8:02}-{=u8:02} {=u8:02}:{=u8:02}:{=u8:02} (set={})",
            dt.year(), dt.month(), dt.day(), dt.hour(), dt.minute(), dt.second(), need_set
        );
    } else {
        defmt::warn!("RTC: read failed");
    }

    // RGB LED (共阳极, 低电平点亮): PE7=红 PE8=绿 PE9=蓝, 初始高电平全灭
    let mut red = Output::new(p.PE7, Level::High, Speed::Low);
    let mut green = Output::new(p.PE8, Level::High, Speed::Low);
    let mut blue = Output::new(p.PE9, Level::High, Speed::Low);
    // 有源蜂鸣器 PB2 高电平响: 默认拉低保持静音, 仅蜂鸣器页遥控 PLAY 触发 120ms
    let beep = Output::new(p.PB2, Level::Low, Speed::Low);

    // LCD: SPI3 (PB3=SCK, PB5=MOSI), DC=PB4, RST=PB6, CS=PD7, 背光=PB7
    let mut spi_cfg = SpiConfig::default();
    spi_cfg.frequency = Hertz(40_000_000);
    let spi = Spi::new_blocking_txonly(p.SPI3, p.PB3, p.PB5, spi_cfg);
    let mut lcd = Lcd::new(spi, p.PB4, p.PD7, p.PB6, p.PB7);
    lcd.init().await;
    // lcd.init() 结束时会清成白屏; 立刻切黑并显示启动提示, 后续初始化/联网期间不再白屏
    lcd.fill_rect(0, 0, LCD_WIDTH - 1, LCD_HEIGHT - 1, COLOR_BLACK);
    lcd.show_string(12, 110, "Initializing...", COLOR_CYAN, COLOR_BLACK);
    defmt::info!("LCD init done");

    // ICM20608 I2C bit-bang: PC0=SCL, PC1=SDA (AD0 板上接地 -> 0x68)
    // I2C bit-bang: PC0/PC1 共享给 ICM20608 + AP3216C, PD6=SCL2 + PC1 给 AHT10
    let mut i2c = BitI2c::new_dual(p.PC0, p.PD6, p.PC1);
    let mut imu = Icm20608::new();
    let id = imu.who_am_i(&mut i2c);
    let imu_ok = imu.init(&mut i2c);
    defmt::info!("ICM20608 who_am_i = {=u8:#x}, init ok = {}", id.unwrap_or(0), imu_ok);

    let mut aht = Aht10::new();
    let aht_ok = aht.init(&mut i2c);
    defmt::info!("AHT10 init ok={}", aht_ok);

    let mut ap = Ap3216c::new();
    let ap_ok = ap.init(&mut i2c);
    defmt::info!("AP3216C init ok={}", ap_ok);

    // ES8388 音频供电 (PA15 高有效) + 初始化 (与 AP3216C/ICM20608 共用 PC0/PC1)
    let mut audio_pwr = Output::new(p.PA15, Level::Low, Speed::High);
    audio_pwr.set_low();
    Timer::after(Duration::from_millis(4)).await;
    audio_pwr.set_high();
    Timer::after(Duration::from_millis(80)).await;
    let es_ok = es8388::init(&mut i2c);
    if es_ok {
        let vol = AUDIO_VOLUME.load(Ordering::Relaxed);
        let _ = es8388::set_volume(&mut i2c, vol);
        defmt::info!("ES8388 init ok (vol={})", vol as u32);
    } else {
        defmt::warn!("ES8388 init failed (I2C no ack?)");
    }

    // 红外接收: PB1 = TIM3_CH4 (AF2) 输入捕获, NEC 38kHz 解码
    let mut ir_pin = embassy_stm32::gpio::Flex::new(p.PB1);
    ir_pin.set_as_af_unchecked(2, embassy_stm32::gpio::AfType::input(Pull::Up));
    ir::init(embassy_stm32::timer::low_level::Timer::new(p.TIM3));
    core::mem::forget(ir_pin);
    defmt::info!("IR receiver init: PB1=TIM3_CH4 input capture");

    // ADC1 内部通道: VREFINT + 内部温度传感器
    let mut adc = Adc::new(p.ADC1);
    let mut vref_ch = adc.enable_vrefint();
    let mut temp_ch = adc.enable_temperature();
    cortex_m::asm::delay(10_000); // 内部参考/温度传感器稳定 >10us
    let _ = (&mut vref_ch, &mut temp_ch);
    let ts_cal1 = unsafe { core::ptr::read_volatile(0x1FFF_75A8 as *const u16) } as u32;
    let ts_cal2 = unsafe { core::ptr::read_volatile(0x1FFF_75CA as *const u16) } as u32;
    let vref_cal = unsafe { core::ptr::read_volatile(0x1FFF_75AA as *const u16) } as u32;
    defmt::info!("ADC cal: vref_cal={} ts_cal1={} ts_cal2={}", vref_cal, ts_cal1, ts_cal2);

    // DAC1 CH1 -> PA4 (DAC_OUT1)
    let mut dac = DacChannel::new_blocking::<embassy_stm32::peripherals::DAC1, Ch1>(p.DAC1, p.PA4);
    dac.set(Value::Bit12Right(0));
    defmt::info!("ADC1 VREFINT/TEMP and DAC1 PA4 init");

    // TIM4: 10kHz 计数, ARR=2499 -> 4Hz 更新中断 (4 次累加 1Hz 计数; 实验8)
    let mut tim4 = embassy_stm32::timer::low_level::Timer::new(p.TIM4);
    tim4.set_counting_mode(embassy_stm32::timer::low_level::CountingMode::EdgeAlignedUp);
    tim4.set_tick_freq(Hertz(10_000));
    tim4.set_max_compare_value(2499u16); // 10kHz / 2500 = 4Hz 更新中断 (4 次 = 1Hz 计数)
    tim4.enable_update_interrupt(true);
    let _ = tim4.clear_update_interrupt();
    tim4.start();
    TIM4::unpend();
    unsafe { TIM4::enable() };
    core::mem::forget(tim4);
    defmt::info!("TIM4 1Hz interrupt started");

    // 串口遥测: USART1 TX (PA9), 115200 8N1 -> USB-TTL (CH340 /dev/ttyUSB0) 或经 USART1 跳帽接 ST-Link VCP
    let mut uart_cfg = UartConfig::default(); // baudrate = 115200
    uart_cfg.rx_pull = Pull::Up;
    let uart = match Uart::new_blocking(p.USART1, p.PA10, p.PA9, uart_cfg) {
        Ok(u) => u,
        Err(_) => {
            defmt::error!("USART1 init failed");
            loop {
                Timer::after(Duration::from_secs(1)).await;
            }
        }
    };
    let (mut uart, _uart_rx) = uart.split();
    console::init();
    defmt::info!("USART1 telemetry + USMART console ready at 115200 (RX=PA10 TX=PA9)");
    {
        let f = BOOT_RESET_FLAGS.load(Ordering::Relaxed);
        let mut lb = LineBuf::new();
        let _ = core::fmt::write(
            &mut lb,
            format_args!(
                "$BOOT,flags={:#04X},pin={},bor={},sft={},iwdg={},wwdg={},lpwr={}\r\n",
                f,
                f & 1,
                (f >> 1) & 1,
                (f >> 2) & 1,
                (f >> 3) & 1,
                (f >> 4) & 1,
                (f >> 5) & 1
            ),
        );
        let _ = uart.blocking_write(lb.as_bytes());
    }

    defmt::info!("WiFi: onboard AP6181 (BCM43362) on SDMMC1, WICED driver");

    // W25Q128 QSPI Flash: PE10=CLK, PE11=CS, PE12-15=IO0-3
    let qspi = w25q128::init_qspi(
        p.QUADSPI, p.PE12, p.PE13, p.PE14, p.PE15, p.PE10, p.PE11,
    );
    let mut flash = W25q128::new(qspi);
    let fid = flash.read_id();
    let flash_ok = fid == [0xEF, 0x40, 0x18];
    defmt::info!("flash jedec: {=u8:#x} {=u8:#x} {=u8:#x}", fid[0], fid[1], fid[2]);
    defmt::info!("font_zh probe (boot) -> ready={}", font_zh::probe());
    {
        let mut hdr_pre = [0u8; 8];
        flash.read(0x180000, &mut hdr_pre);
        defmt::info!("wifi_image pre-test @0x180000: {=[u8]:#x}", &hdr_pre[..]);
    }
    let flash_rw_ok = {
        let mut buf = [0u8; 64];
        for i in 0..buf.len() {
            buf[i] = (i.wrapping_mul(7)) as u8;
        }
        flash.erase_sector(0x100000); // 用 1MB 处的扇区做测试
        flash.wait_ready();
        flash.write(0x100000, &buf);
        flash.wait_ready();
        let mut rb = [0u8; 64];
        flash.read(0x100000, &mut rb);
        let ok = buf == rb;
        defmt::info!("flash roundtrip ok={}", ok);
        flash.erase_sector(0x100000);
        flash.wait_ready();
        ok
    };

    // 检查 W25Q128 的 wifi_image 分区 (偏移 1.5MB, 512KB) 是否已有工厂固件 (RBL 镜像)
    {
        let mut hdr = [0u8; 16];
        flash.read(0x180000, &mut hdr);
        defmt::info!("wifi_image @0x180000: {=[u8]:#x}", &hdr[..]);
    }

    // TF/SD 卡 (SPI1: PA5=SCK, PA6=MISO, PA7=MOSI; PC3=CS)
    let mut info = SysInfo {
        imu_ok,
        flash_ok,
        flash_id: fid,
        flash_rw_ok,
        sd_ok: false,
        sd_type: 0,
        sd_sectors: 0,
        cfg_ok: false,
        fw_status: FW_UNKNOWN,
    };
    let mut node_cfg = NodeConfig::new();
    let mut sd_spi_cfg = SpiConfig::default();
    sd_spi_cfg.frequency = Hertz(400_000);
    sd_spi_cfg.miso_pull = Pull::Up;
    let sd_spi = Spi::new_blocking(p.SPI1, p.PA5, p.PA7, p.PA6, sd_spi_cfg);
    let sd_cs = Output::new(p.PC3, Level::High, Speed::High);
    let mut sd = SdCard::new(sd_spi, sd_cs);
    let sd_ok = sd.init();
    defmt::info!(
        "SD init ok={}, type={=u8:#x}, sectors={} ({} MB)",
        sd_ok,
        sd.card_type,
        sd.sector_count,
        (sd.sector_count as u64 * 512) / (1024 * 1024)
    );
    if sd_ok {
        handle_sd_mounted(&mut sd, &mut flash, &mut info, &mut node_cfg);
    } else {
        defmt::info!("TF: no card detected at boot");
    }
    // TF 卡由主循环热插拔检测和 USB MSC 任务共享
    let sd_mutex: &'static SdMutex = SD_CARD_CELL.init(Mutex::new(sd));

    // 应用 pandora.cfg 中的时区设置 (默认 UTC+8)
    TZ_OFFSET_HOURS.store(node_cfg.tz_offset_hours as i32, Ordering::Relaxed);

    // 在耗时的 WiFi 初始化/连接之前先绘制主界面, 避免长时间停留在白屏
    let mut page: u8 = PAGE_IMU;
    lcd.fill_rect(0, 0, LCD_WIDTH - 1, LCD_HEIGHT - 1, COLOR_BLACK);
    draw_header(&mut lcd, page, &rtc_time);
    draw_page(&mut lcd, page, &info, &node_cfg, LED_ENABLED.load(Ordering::Relaxed));
    draw_footer(&mut lcd, page);
    defmt::info!("UI initial frame drawn");

    // AP6181 WiFi: PD1=WL_REG_ON 上电 (低->高), 然后 SDIO 枚举 + WICED 初始化
    let mut wifi_reg_on = Output::new(p.PD1, Level::Low, Speed::Low);
    Timer::after(Duration::from_millis(1000)).await;
    wifi_reg_on.set_high();
    Timer::after(Duration::from_millis(500)).await;

    wiced::init_heap();
    let sdmmc = SDMMC_CELL.init(Sdmmc::new_4bit(
        p.SDMMC1,
        p.DMA2_CH4,
        ApSdIrqs,
        p.PC12,
        p.PD2,
        p.PC8,
        p.PC9,
        p.PC10,
        p.PC11,
        SdmmcConfig::default(),
    ));
    match wiced::init_sdio(sdmmc).await {
        Ok((cccr, fbr)) => defmt::info!(
            "AP6181 SDIO ready: CCCR={=u8:#x} FBR1={=u8:#x}",
            cccr,
            fbr
        ),
        Err(e) => defmt::error!("AP6181 SDIO init failed: {:?}", e),
    }

    defmt::info!("AP6181: wifi_init (firmware download + bus init)...");
    let mut net_stack: Option<&'static mut net::NetStack> = None;
    let mut wifi_mac = [0u8; 6];
    let mut have_wifi_mac = false;
    let wr = wiced::wifi_init();
    defmt::info!("AP6181: wifi_init -> {}", wr);
    if wr == 0 {
        WIFI_STATE.store(WIFI_ST_READY, Ordering::Relaxed);
        if let Some(mac) = wiced::sta_get_mac() {
            wifi_mac = mac;
            have_wifi_mac = true;
            for i in 0..6 {
                WIFI_MAC[i].store(mac[i], Ordering::Relaxed);
            }
            WIFI_MAC_VALID.store(true, Ordering::Relaxed);
            defmt::info!(
                "AP6181 MAC: {=u8:#x}:{=u8:#x}:{=u8:#x}:{=u8:#x}:{=u8:#x}:{=u8:#x}",
                mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
            );
        }
        if node_cfg.valid() {
            let mut joined = false;
            for attempt in 0..4u32 {
                WIFI_STATE.store(WIFI_ST_JOINING, Ordering::Relaxed);
                let t0 = net::now_ms();
                let sr = wiced::scan_start();
                defmt::info!(
                    "AP6181: join attempt {}/4 scan_start -> {}",
                    attempt + 1,
                    sr
                );
                let mut found = false;
                if sr == 0 && wiced::scan_wait(4000) {
                    let cnt = wiced::scan_count();
                    if let Some(ap) = wiced::scan_find(node_cfg.ssid_str()) {
                        found = true;
                        defmt::info!(
                            "AP6181: AP ch={} sec={=i32:#x} rssi={} bssid={=[u8]:#x} ({} results)",
                            ap.channel,
                            ap.security,
                            ap.rssi,
                            &ap.bssid[..],
                            cnt as u32
                        );
                        let jr = wiced::sta_join_at(
                            node_cfg.ssid_str(),
                            node_cfg.pass_str(),
                            ap.security,
                            ap.bssid,
                            ap.channel,
                        );
                        let (ev, evcnt) = wiced::last_event();
                        defmt::info!(
                            "AP6181: join -> {} event={} evcnt={} elapsed={}ms",
                            jr,
                            ev,
                            evcnt,
                            net::now_ms().wrapping_sub(t0)
                        );
                        if jr == 0 {
                            joined = true;
                            break;
                        }
                    }
                }
                if !found {
                    defmt::warn!(
                        "AP6181: attempt {} failed (scan done or AP not found)",
                        attempt + 1
                    );
                }
                Timer::after(Duration::from_millis(600)).await;
            }
            if joined {
                WIFI_STATE.store(WIFI_ST_JOINED, Ordering::Relaxed);
                if have_wifi_mac {
                    let seed = rng_seed;
                    net_stack = Some(net::NetStack::new(
                        wifi_mac,
                        node_cfg.server_host_str(),
                        node_cfg.server_port,
                        node_cfg.dns_server_str(),
                        seed,
                        node_cfg.hostname_str(),
                        node_cfg.ntp_server_str(),
                    ));
                    defmt::info!("NET stack started (DHCP + TCP client)");
                }
            } else {
                WIFI_STATE.store(WIFI_ST_INIT_FAIL, Ordering::Relaxed);
                WIFI_LAST_ERR.store(-2, Ordering::Relaxed);
            }
        }
    } else {
        WIFI_STATE.store(WIFI_ST_INIT_FAIL, Ordering::Relaxed);
        WIFI_LAST_ERR.store(wr, Ordering::Relaxed);
    }

    // USB OTG FS Mass Storage: 将 TF 卡作为 U 盘暴露给 PC (PA11=D-, PA12=D+)
    {
        let ep_out_buf = USB_EP_OUT_BUF.init([0u8; 256]);
        let usb_driver = embassy_stm32::usb::Driver::new_fs(
            p.USB_OTG_FS,
            UsbIrqs,
            p.PA12,
            p.PA11,
            ep_out_buf,
            embassy_stm32::usb::Config::default(),
        );
        let mut usb_cfg = embassy_usb::Config::new(0x0483, 0x5720);
        usb_cfg.manufacturer = Some("Pandora");
        usb_cfg.product = Some("TF Card MSC");
        usb_cfg.serial_number = Some("PANDORA-TF");
        usb_cfg.composite_with_iads = false;
        usb_cfg.device_class = 0x00;
        usb_cfg.device_sub_class = 0x00;
        usb_cfg.device_protocol = 0x00;
        usb_cfg.self_powered = true;
        usb_cfg.max_power = 100;
        let cfg_desc = USB_CFG_DESC_BUF.init([0u8; 128]);
        let bos_desc = USB_BOS_DESC_BUF.init([0u8; 64]);
        let msos_desc = USB_MSOS_DESC_BUF.init([0u8; 32]);
        let control_buf = USB_CONTROL_BUF.init([0u8; 64]);
        let mut builder = embassy_usb::Builder::new(
            usb_driver, usb_cfg, cfg_desc, bos_desc, msos_desc, control_buf,
        );
        let ctrl = USB_MSC_CTRL.init(usb_msc::Control);
        let (usb_ep_out, usb_ep_in) = usb_msc::new_class(&mut builder, ctrl);
        let usb_dev = builder.build();
        defmt::info!("USB MSC ready: TF card as USB mass storage (OTG FS PA11/PA12)");
        // USB 中断保持默认最高优先级, 软件执行器用较低优先级 P2
        TIM7::set_priority(Priority::P2);
        let usb_sp = USB_EXECUTOR.start(embassy_stm32::pac::Interrupt::TIM7);
        usb_sp.spawn(usb_device_task(SendUsbDevice(usb_dev)).unwrap());
        usb_sp.spawn(usb_msc_task(usb_ep_out, usb_ep_in, sd_mutex).unwrap());
    }

    // 按键: KEY0=PD10 (下一页), KEY1=PD9 (当前页动作), KEY2=PD8 (上一页), 使用 EXTI 中断
    let key0 = ExtiInput::new(p.PD10, p.EXTI10, Pull::Up, KeyIrqs);
    let key1 = ExtiInput::new(p.PD9, p.EXTI9, Pull::Up, KeyIrqs);
    let key2 = ExtiInput::new(p.PD8, p.EXTI8, Pull::Up, KeyIrqs);

    // 看门狗在启动/网络初始化完成后启动: IWDG 5s, WWDG 20ms(窗口 2ms), 独立任务 5ms 喂狗
    let mut iwdg = IndependentWatchdog::new(p.IWDG, 5_000_000);
    iwdg.unleash();
    let wwdg = WindowWatchdog::new(p.WWDG, 25_000, 0);
    WWDG_ACTIVE.store(true, Ordering::Relaxed);
    defmt::info!("WDT: IWDG started (5s), WWDG started (25ms)");

    // WK_UP(PC13) 上升沿 EXTI 唤醒任务 + EXTI 按键任务 + WWDG 喂狗任务
    let wkup = ExtiInput::new(p.PC13, p.EXTI13, Pull::Down, KeyIrqs);
    sp.spawn(wkup_task(wkup).unwrap());
    sp.spawn(key_exti_task(key0, 1).unwrap());
    sp.spawn(key_exti_task(key1, 2).unwrap());
    sp.spawn(key_exti_task(key2, 4).unwrap());
    sp.spawn(wwdg_task(wwdg).unwrap());
    sp.spawn(beep_task(beep).unwrap());
    sp.spawn(
        audio::audio_task(
            p.SAI1,
            p.PE2,
            p.PE3,
            p.PE4,
            p.PE5,
            p.PE6,
            p.DMA2_CH1,
            p.DMA2_CH2,
            sd_mutex,
        )
        .unwrap(),
    );

    const VALUE_X: u16 = 136;

    // 启动/联网等待阶段结束, RGB 由 TIM4 中断改为 1Hz 闪烁
    BOOT_LED_ACTIVE.store(false, Ordering::Relaxed);
    red.set_high();
    green.set_high();
    blue.set_high();

    // 主循环: 按键扫描 + 周期读取 IMU 刷新屏幕/遥测 + TF 卡热插拔检测
    let mut loops: u32 = 0;
    let mut sd_miss: u8 = 0;
    let mut last_rtc_sec: u8 = 0xFF;
    let mut tick: u32 = 0;
    let mut aht_wait_ticks: u8 = 0;
    let mut last_activity = Instant::now();
    let mut last_wkup: u32 = 0;
    let mut wake_suppress: u8 = 0;
    let mut last_usb_active = false;
    let mut img_load_needed = false;
    let mut cmd_buf = [0u8; 96];
    let mut cmd_len = 0usize;
    loop {
        // 喂独立看门狗
        iwdg.pet();

        // USB MSC 连接状态变化输出到 USART1, 方便串口诊断
        let usb_now = usb_msc::USB_ACTIVE.load(Ordering::Relaxed);
        if usb_now != last_usb_active {
            last_usb_active = usb_now;
            let line: &[u8] = if usb_now {
                b"$LOG,USB,active=1\r\n"
            } else {
                b"$LOG,USB,active=0\r\n"
            };
            let _ = uart.blocking_write(line);
        }

        // 每秒刷新标题栏时间
        if let Ok(dt) = rtc_time.now() {
            if dt.second() != last_rtc_sec {
                last_rtc_sec = dt.second();
                show_header_time(&mut lcd, &rtc_time);
            }
        }

        // 读取 EXTI 按键事件 (key_task 已做 30ms 消抖) 与 WK_UP 事件
        let mut kev = KEY_EVENTS.swap(0, Ordering::Relaxed);
        let wk = WKUP_COUNT.load(Ordering::Relaxed);
        let mut wk_pressed = false;
        if wk != last_wkup {
            last_wkup = wk;
            wk_pressed = true;
        }
        if wake_suppress > 0 {
            wake_suppress -= 1;
            kev = 0;
            wk_pressed = false;
        }
        let mut activity = kev != 0 || wk_pressed;
        let page_before = page;
        let mut page_changed = false;
        let mut led_changed = false;
        let mut footer_changed = false;

        // USMART 风格串口命令行 (USART1 RX/TX 115200，ISR 环形缓冲，回车执行)
        for _ in 0..64 {
            if let Some(b) = console::poll_byte() {
                    if b == b'\r' || b == b'\n' {
                        if cmd_len > 0 {
                            let line = core::str::from_utf8(&cmd_buf[..cmd_len]).unwrap_or("");
                            defmt::info!("USMART: {}", line);
                            let cmd = parse_console_cmd(line);
                            match cmd {
                                ConsoleCmd::Help => {
                                    console_reply(&mut uart, "USMART commands:");
                                    console_reply(&mut uart, " help | status | page <1-10|next|prev>");
                                    console_reply(&mut uart, " vol <0-33|+|-> | play [n] | pause | stop | next | lastrec");
                                    console_reply(&mut uart, " rec [start|stop] | led on|off|auto|red|green|blue");
                                    console_reply(&mut uart, " dac on|off|step | beep [ms] | ntp | ping");
                                    console_reply(&mut uart, " imu on|off|raw|scaled");
                                }
                                ConsoleCmd::Status => {
                                    let mut lb = LineBuf::new();
                                    let _ = core::fmt::write(
                                        &mut lb,
                                        format_args!(
                                            "page={}/{} vol={} audio={} sd={}",
                                            page + 1,
                                            PAGE_COUNT,
                                            AUDIO_VOLUME.load(Ordering::Relaxed),
                                            audio::state(),
                                            if info.sd_ok { 1 } else { 0 }
                                        ),
                                    );
                                    console_reply(&mut uart, lb.as_str());
                                }
                                ConsoleCmd::Page(t) => {
                                    request_page(&mut page, &mut page_changed, t);
                                    footer_changed = true;
                                }
                                ConsoleCmd::NextPage => {
                                    let t = (page + 1) % PAGE_COUNT;
                                    request_page(&mut page, &mut page_changed, t);
                                    footer_changed = true;
                                }
                                ConsoleCmd::PrevPage => {
                                    let t = if page == 0 { PAGE_COUNT - 1 } else { page - 1 };
                                    request_page(&mut page, &mut page_changed, t);
                                    footer_changed = true;
                                }
                                ConsoleCmd::VolSet(v) => {
                                    AUDIO_VOLUME.store(v.min(33), Ordering::Relaxed);
                                    let _ = es8388::set_volume(&mut i2c, v.min(33));
                                    footer_changed = true;
                                    if page == PAGE_PLAY {
                                        draw_play_volume(&mut lcd);
                                    }
                                    console_reply(&mut uart, "OK vol");
                                }
                                ConsoleCmd::VolStep(d) => {
                                    adjust_volume(&mut i2c, d);
                                    footer_changed = true;
                                    if page == PAGE_PLAY {
                                        draw_play_volume(&mut lcd);
                                    }
                                    console_reply(&mut uart, "OK vol");
                                }
                                ConsoleCmd::Play(t) => {
                                    let st = audio::state();
                                    if st == audio::STATE_PLAYING || st == audio::STATE_PAUSED || st == audio::STATE_RECORDING {
                                        let _ = audio::send(audio::AudioCmd::Stop);
                                    }
                                    if es8388::configure_playback(&mut i2c, AUDIO_VOLUME.load(Ordering::Relaxed)) {
                                        let track = if t == 255 { audio::track() } else { t };
                                        let _ = audio::send(audio::AudioCmd::StartPlay(track));
                                        console_reply(&mut uart, "OK play");
                                    } else {
                                        console_reply(&mut uart, "ERR es8388");
                                    }
                                }
                                ConsoleCmd::Pause => {
                                    let _ = audio::send(audio::AudioCmd::TogglePause);
                                    console_reply(&mut uart, "OK pause-toggle");
                                }
                                ConsoleCmd::Stop => {
                                    if audio::state() == audio::STATE_RECORDING {
                                        let _ = audio::send(audio::AudioCmd::StopRecord);
                                    } else {
                                        let _ = audio::send(audio::AudioCmd::Stop);
                                    }
                                    console_reply(&mut uart, "OK stop");
                                }
                                ConsoleCmd::NextTrack => {
                                    let _ = audio::send(audio::AudioCmd::NextTrack);
                                    console_reply(&mut uart, "OK next");
                                }
                                ConsoleCmd::LastRec => {
                                    if es8388::configure_playback(&mut i2c, AUDIO_VOLUME.load(Ordering::Relaxed)) {
                                        let _ = audio::send(audio::AudioCmd::StartPlayLastRecord);
                                        console_reply(&mut uart, "OK lastrec");
                                    } else {
                                        console_reply(&mut uart, "ERR es8388");
                                    }
                                }
                                ConsoleCmd::RecStart | ConsoleCmd::RecStop | ConsoleCmd::RecToggle => {
                                    let st = audio::state();
                                    let start = match cmd {
                                        ConsoleCmd::RecStart => true,
                                        ConsoleCmd::RecStop => false,
                                        _ => st != audio::STATE_RECORDING,
                                    };
                                    if start {
                                        if st == audio::STATE_PLAYING || st == audio::STATE_PAUSED || st == audio::STATE_RECORDING {
                                            let _ = audio::send(audio::AudioCmd::Stop);
                                        }
                                        if es8388::configure_record(&mut i2c) {
                                            let _ = audio::send(audio::AudioCmd::StartRecord);
                                            console_reply(&mut uart, "OK rec start");
                                        } else {
                                            console_reply(&mut uart, "ERR es8388");
                                        }
                                    } else {
                                        let _ = audio::send(audio::AudioCmd::StopRecord);
                                        console_reply(&mut uart, "OK rec stop");
                                    }
                                }
                                ConsoleCmd::LedOn | ConsoleCmd::LedOff => {
                                    let on = matches!(cmd, ConsoleCmd::LedOn);
                                    LED_ENABLED.store(on, Ordering::Relaxed);
                                    apply_rgb(&mut red, &mut green, &mut blue, on, LED_MODE.load(Ordering::Relaxed));
                                    led_changed = true;
                                    footer_changed = true;
                                    console_reply(&mut uart, if on { "OK led on" } else { "OK led off" });
                                }
                                ConsoleCmd::LedMode(m) => {
                                    LED_MODE.store(m, Ordering::Relaxed);
                                    apply_rgb(&mut red, &mut green, &mut blue, LED_ENABLED.load(Ordering::Relaxed), m);
                                    led_changed = true;
                                    footer_changed = true;
                                    console_reply(&mut uart, "OK led mode");
                                }
                                ConsoleCmd::DacOn | ConsoleCmd::DacOff => {
                                    let on = matches!(cmd, ConsoleCmd::DacOn);
                                    DAC_ENABLED.store(on, Ordering::Relaxed);
                                    if !on {
                                        dac.set(Value::Bit12Right(0));
                                        DAC_LAST.store(0, Ordering::Relaxed);
                                    }
                                    footer_changed = true;
                                    if page == PAGE_DIAG {
                                        update_diag_dynamic(&mut lcd);
                                    }
                                    console_reply(&mut uart, if on { "OK dac on" } else { "OK dac off" });
                                }
                                ConsoleCmd::DacStep => {
                                    if DAC_ENABLED.load(Ordering::Relaxed) {
                                        let dv = (DAC_LAST.load(Ordering::Relaxed) + 512) & 0xFFF;
                                        dac.set(Value::Bit12Right(dv as u16));
                                        DAC_LAST.store(dv, Ordering::Relaxed);
                                        if page == PAGE_DIAG {
                                            update_diag_dynamic(&mut lcd);
                                        }
                                        console_reply(&mut uart, "OK dac step");
                                    } else {
                                        console_reply(&mut uart, "ERR dac off");
                                    }
                                }
                                ConsoleCmd::Beep(ms) => {
                                    if trigger_beep_ms(ms) {
                                        console_reply(&mut uart, "OK beep");
                                    } else {
                                        console_reply(&mut uart, "ERR beeping");
                                    }
                                }
                                ConsoleCmd::Ntp => {
                                    if let Some(net) = net_stack.as_deref_mut() {
                                        net.request_ntp_sync();
                                        console_reply(&mut uart, "OK ntp");
                                    } else {
                                        console_reply(&mut uart, "ERR net not ready");
                                    }
                                }
                                ConsoleCmd::Ping => {
                                    if let Some(net) = net_stack.as_deref_mut() {
                                        let ok = net.send(b"$PING\r\n");
                                        net.poll();
                                        console_reply(&mut uart, if ok { "OK ping sent" } else { "ERR tcp not connected" });
                                    } else {
                                        console_reply(&mut uart, "ERR net not ready");
                                    }
                                }
                                ConsoleCmd::ImuTelem(on) => {
                                    IMU_TELEMETRY_ENABLED.store(on, Ordering::Relaxed);
                                    footer_changed = true;
                                    console_reply(&mut uart, if on { "OK imu telemetry on" } else { "OK imu telemetry off" });
                                }
                                ConsoleCmd::ImuScaled(sc) => {
                                    IMU_SCALED.store(sc, Ordering::Relaxed);
                                    footer_changed = true;
                                    console_reply(&mut uart, if sc { "OK imu scaled" } else { "OK imu raw" });
                                }
                                ConsoleCmd::Unknown => {
                                    console_reply(&mut uart, "ERR unknown cmd (help)");
                                }
                            }
                            cmd_len = 0;
                        }
                    } else if b == 8 || b == 127 {
                        if cmd_len > 0 {
                            cmd_len -= 1;
                        }
                    } else if cmd_len < cmd_buf.len() {
                        cmd_buf[cmd_len] = b;
                        cmd_len += 1;
                    }
            } else {
                break;
            }
        }
        if cmd_len > 0 {
            activity = true;
        }

        if kev & 1 != 0 {
            let target = (page + 1) % PAGE_COUNT;
            request_page(&mut page, &mut page_changed, target);
        }
        if kev & 4 != 0 {
            let target = if page == 0 { PAGE_COUNT - 1 } else { page - 1 };
            request_page(&mut page, &mut page_changed, target);
        }
        // KEY1: 当前页面开关/触发功能
        if kev & 2 != 0 {
            footer_changed = true;
            match page {
                PAGE_IMU => {
                    let now = !IMU_TELEMETRY_ENABLED.load(Ordering::Relaxed);
                    IMU_TELEMETRY_ENABLED.store(now, Ordering::Relaxed);
                    defmt::info!("KEY1: IMU telemetry -> {}", if now { "ON" } else { "OFF" });
                }
                PAGE_SYS => {
                    let now = !LED_ENABLED.load(Ordering::Relaxed);
                    LED_ENABLED.store(now, Ordering::Relaxed);
                    apply_rgb(
                        &mut red,
                        &mut green,
                        &mut blue,
                        now,
                        LED_MODE.load(Ordering::Relaxed),
                    );
                    led_changed = true;
                    defmt::info!("KEY1: RGB LED -> {}", if now { "ON" } else { "OFF" });
                }
                PAGE_NET => {
                    if let Some(net) = net_stack.as_deref_mut() {
                        net.request_ntp_sync();
                        defmt::info!("KEY1: NTP sync requested");
                    } else {
                        defmt::warn!("KEY1: NTP sync ignored (network not ready)");
                    }
                }
                PAGE_DIAG => {
                    let now = !DAC_ENABLED.load(Ordering::Relaxed);
                    DAC_ENABLED.store(now, Ordering::Relaxed);
                    if !now {
                        dac.set(Value::Bit12Right(0));
                        DAC_LAST.store(0, Ordering::Relaxed);
                    }
                    defmt::info!("KEY1: DAC -> {}", if now { "ON" } else { "OFF" });
                    if page == PAGE_DIAG {
                        update_diag_dynamic(&mut lcd);
                    }
                }
                PAGE_IR => {
                    ir::reset_stats();
                    defmt::info!("KEY1: IR stats cleared");
                    if page == PAGE_IR {
                        update_ir_dynamic(&mut lcd);
                    }
                }
                PAGE_BUZZ => {
                    if trigger_beep() {
                        defmt::info!("KEY1: BEEP 120ms trigger");
                    }
                }
                PAGE_ZH => {
                    let s = ZH_STYLE.load(Ordering::Relaxed) ^ 1;
                    ZH_STYLE.store(s, Ordering::Relaxed);
                    defmt::info!("KEY1: ZH style -> {}", s);
                    if page == PAGE_ZH {
                        draw_zh_page(&mut lcd);
                    }
                }
                PAGE_IMG => {
                    let idx = (IMG_INDEX.load(Ordering::Relaxed) + 1) % IMG_PATHS.len() as u8;
                    IMG_INDEX.store(idx, Ordering::Relaxed);
                    img_load_needed = true;
                    defmt::info!("KEY1: image index -> {}", idx as u32);
                }
                PAGE_PLAY => {
                    let st = audio::state();
                    if st == audio::STATE_PLAYING || st == audio::STATE_PAUSED {
                        let _ = audio::send(audio::AudioCmd::TogglePause);
                        defmt::info!("KEY1: audio pause toggle");
                    } else if info.sd_ok {
                        if es8388::configure_playback(&mut i2c, AUDIO_VOLUME.load(Ordering::Relaxed)) {
                            let t = audio::track();
                            let _ = audio::send(audio::AudioCmd::StartPlay(t));
                            defmt::info!("KEY1: audio play track={}", t);
                        } else {
                            defmt::warn!("KEY1: ES8388 playback config failed");
                        }
                    } else {
                        defmt::warn!("KEY1: play ignored (TF not ready)");
                    }
                }
                PAGE_REC => {
                    let st = audio::state();
                    if st == audio::STATE_RECORDING {
                        let _ = audio::send(audio::AudioCmd::StopRecord);
                        defmt::info!("KEY1: record stop/save");
                    } else if st == audio::STATE_PLAYING || st == audio::STATE_PAUSED {
                        let _ = audio::send(audio::AudioCmd::Stop);
                        defmt::info!("KEY1: stop last recording playback");
                    } else if info.sd_ok {
                        if es8388::configure_record(&mut i2c) {
                            let _ = audio::send(audio::AudioCmd::StartRecord);
                            defmt::info!("KEY1: record start");
                        } else {
                            defmt::warn!("KEY1: ES8388 record config failed");
                        }
                    } else {
                        defmt::warn!("KEY1: record ignored (TF not ready)");
                    }
                }
                _ => {}
            }
        }

        // WK_UP: 当前页面第二动作
        if wk_pressed {
            footer_changed = true;
            match page {
                PAGE_IMU => {
                    let now = !IMU_SCALED.load(Ordering::Relaxed);
                    IMU_SCALED.store(now, Ordering::Relaxed);
                    defmt::info!("WK_UP: IMU units -> {}", if now { "SCALED" } else { "RAW" });
                }
                PAGE_SYS => {
                    let m = (LED_MODE.load(Ordering::Relaxed) + 1) % 4;
                    LED_MODE.store(m, Ordering::Relaxed);
                    apply_rgb(
                        &mut red,
                        &mut green,
                        &mut blue,
                        LED_ENABLED.load(Ordering::Relaxed),
                        m,
                    );
                    if page == PAGE_SYS {
                        show_led_row(&mut lcd, 34 + 5 * 21, LED_ENABLED.load(Ordering::Relaxed));
                    }
                    defmt::info!("WK_UP: RGB mode -> {}", led_mode_name(m));
                }
                PAGE_NET => {
                    if let Some(net) = net_stack.as_deref_mut() {
                        if net.send(b"$PING\r\n") {
                            net.poll();
                            defmt::info!("WK_UP: TCP PING sent");
                        } else {
                            defmt::warn!("WK_UP: TCP PING ignored (not connected)");
                        }
                    } else {
                        defmt::warn!("WK_UP: TCP PING ignored (network not ready)");
                    }
                }
                PAGE_DIAG => {
                    if DAC_ENABLED.load(Ordering::Relaxed) {
                        let dv = (DAC_LAST.load(Ordering::Relaxed) + 512) & 0xFFF;
                        dac.set(Value::Bit12Right(dv as u16));
                        DAC_LAST.store(dv, Ordering::Relaxed);
                        defmt::info!("WK_UP: DAC step -> {}", dv);
                        if page == PAGE_DIAG {
                            update_diag_dynamic(&mut lcd);
                        }
                    } else {
                        defmt::warn!("WK_UP: DAC step ignored (DAC off)");
                    }
                }
                PAGE_IR => {
                    let hold = !IR_HOLD.load(Ordering::Relaxed);
                    IR_HOLD.store(hold, Ordering::Relaxed);
                    if page == PAGE_IR {
                        lcd.fill_rect(120, IR_ROW_Y[0], 232, IR_ROW_Y[0] + 15, COLOR_BLACK);
                        lcd.show_string(
                            120,
                            IR_ROW_Y[0],
                            if hold { "HOLD (WK)" } else { "NEC 38kHz" },
                            if hold { COLOR_YELLOW } else { COLOR_GREEN },
                            COLOR_BLACK,
                        );
                        if !hold {
                            update_ir_dynamic(&mut lcd);
                        }
                    }
                    defmt::info!("WK_UP: IR hold -> {}", hold);
                }
                PAGE_BUZZ => {
                    if trigger_beep_ms(500) {
                        defmt::info!("WK_UP: BEEP 500ms");
                    }
                }
                PAGE_ZH => {
                    let sample = (ZH_SAMPLE.load(Ordering::Relaxed) + 1) & 1;
                    ZH_SAMPLE.store(sample, Ordering::Relaxed);
                    if page == PAGE_ZH {
                        draw_zh_page(&mut lcd);
                    }
                    defmt::info!("WK_UP: ZH sample -> {}", sample as u32 + 1);
                }
                PAGE_IMG => {
                    let len = IMG_PATHS.len() as u8;
                    let idx = (IMG_INDEX.load(Ordering::Relaxed) + len - 1) % len;
                    IMG_INDEX.store(idx, Ordering::Relaxed);
                    img_load_needed = true;
                    defmt::info!("WK_UP: prev image -> {}", idx as u32);
                }
                PAGE_PLAY => {
                    let st = audio::state();
                    if st == audio::STATE_PLAYING || st == audio::STATE_PAUSED {
                        let _ = audio::send(audio::AudioCmd::NextTrack);
                        defmt::info!("WK_UP: next audio track");
                    } else {
                        defmt::warn!("WK_UP: next track ignored (not playing)");
                    }
                }
                PAGE_REC => {
                    let st = audio::state();
                    if st == audio::STATE_RECORDING {
                        defmt::warn!("WK_UP: play last ignored (recording)");
                    } else if st == audio::STATE_PLAYING || st == audio::STATE_PAUSED {
                        defmt::warn!("WK_UP: play last ignored (audio busy)");
                    } else if info.sd_ok {
                        if es8388::configure_playback(&mut i2c, AUDIO_VOLUME.load(Ordering::Relaxed)) {
                            let _ = audio::send(audio::AudioCmd::StartPlayLastRecord);
                            defmt::info!("WK_UP: play last recording");
                        } else {
                            defmt::warn!("WK_UP: ES8388 playback config failed");
                        }
                    } else {
                        defmt::warn!("WK_UP: play last ignored (TF not ready)");
                    }
                }
                _ => {}
            }
        }

        // 红外遥控按键映射
        if let Some(ev) = ir::scan() {
            activity = true;
            defmt::info!(
                "IR key={=u8} (0x{=u8:02X}) nec_cmd=0x{=u8:02X} addr=0x{=u8:02X} sym={} rep={}",
                ev.key,
                ev.key,
                ev.nec_cmd,
                ev.addr,
                ev.symbol,
                ev.repeat
            );
            if ev.repeat == 0 {
            match ev.key {
                162 => {
                    // POWER: RGB 灯开关
                    let now = !LED_ENABLED.load(Ordering::Relaxed);
                    LED_ENABLED.store(now, Ordering::Relaxed);
                    apply_rgb(
                        &mut red,
                        &mut green,
                        &mut blue,
                        now,
                        LED_MODE.load(Ordering::Relaxed),
                    );
                    led_changed = true;
                }
                98 | 34 => {
                    // UP / LEFT: 上一页
                    let target = if page == 0 { PAGE_COUNT - 1 } else { page - 1 };
                    request_page(&mut page, &mut page_changed, target);
                }
                168 | 194 => {
                    // DOWN / RIGHT: 下一页
                    let target = (page + 1) % PAGE_COUNT;
                    request_page(&mut page, &mut page_changed, target);
                }
                224 => {
                    // VOL-: 音量 -2 (约 -2dB)
                    adjust_volume(&mut i2c, -2);
                    footer_changed = true;
                    if page == PAGE_PLAY {
                        draw_play_volume(&mut lcd);
                    }
                }
                144 => {
                    // VOL+: 音量 +2 (约 +2dB)
                    adjust_volume(&mut i2c, 2);
                    footer_changed = true;
                    if page == PAGE_PLAY {
                        draw_play_volume(&mut lcd);
                    }
                }
                2 => {
                    // PLAY: 仅在蜂鸣器页触发短响 120ms; 其他页回到 IMU 页
                    if page == PAGE_BUZZ {
                        if trigger_beep() {
                            defmt::info!("BEEP: 120ms trigger (page 6 PLAY)");
                        }
                    } else {
                        request_page(&mut page, &mut page_changed, PAGE_IMU);
                    }
                }
                226 | 82 | 104 => {
                    // ALIENTEK / DELETE / 1: 回 IMU 页
                    request_page(&mut page, &mut page_changed, PAGE_IMU);
                }
                152 => {
                    request_page(&mut page, &mut page_changed, PAGE_SYS);
                }
                176 => {
                    request_page(&mut page, &mut page_changed, PAGE_NET);
                }
                48 => {
                    request_page(&mut page, &mut page_changed, PAGE_DIAG);
                }
                24 => {
                    request_page(&mut page, &mut page_changed, PAGE_IR);
                }
                122 => {
                    // 6: 蜂鸣器页
                    request_page(&mut page, &mut page_changed, PAGE_BUZZ);
                }
                16 => {
                    // 7: 汉字显示页
                    request_page(&mut page, &mut page_changed, PAGE_ZH);
                }
                56 => {
                    // 8: 图片显示页
                    request_page(&mut page, &mut page_changed, PAGE_IMG);
                }
                _ => {}
            }
            }
        }

        if page_changed {
            if (page_before == PAGE_PLAY || page_before == PAGE_REC) && page != page_before {
                let _ = audio::send(audio::AudioCmd::Stop);
            }
            defmt::info!("page -> {}/{}", page + 1, PAGE_COUNT);
            show_header_page(&mut lcd, page);
            draw_page(&mut lcd, page, &info, &node_cfg, LED_ENABLED.load(Ordering::Relaxed));
            draw_footer(&mut lcd, page);
            if page == PAGE_IMG {
                img_load_needed = true;
            }
        }
        if led_changed {
            let on = LED_ENABLED.load(Ordering::Relaxed);
            defmt::info!("RGB LED -> {}", if on { "ON" } else { "OFF" });
            if page == PAGE_SYS {
                show_led_row(&mut lcd, 34 + 5 * 21, on);
            }
        }
        if !page_changed && (footer_changed || led_changed) {
            draw_footer(&mut lcd, page);
        }
        if img_load_needed && page == PAGE_IMG {
            img_load_needed = false;
            show_image_page(&mut lcd, sd_mutex, &rtc_time, page).await;
            last_activity = Instant::now();
        }

        tick = tick.wrapping_add(1);
        // 传感器/RNG 周期采样
        if aht_ok {
            if aht_wait_ticks > 0 {
                aht_wait_ticks -= 1;
                if aht_wait_ticks == 0 {
                    if let Some((t, h)) = aht.read(&mut i2c) {
                        if (-400..=850).contains(&t) && h <= 1000 {
                            AHT_TEMP_TENTHS.store(t, Ordering::Relaxed);
                            AHT_HUM_TENTHS.store(h, Ordering::Relaxed);
                            AHT_VALID.store(true, Ordering::Relaxed);
                            defmt::info!("AHT10: t={} hum={}", t, h);
                        }
                    }
                }
            } else if tick % 40 == 1 {
                if aht.trigger(&mut i2c) {
                    aht_wait_ticks = 6; // 6 * 50ms = 约 300ms 后读取
                }
            }
        }
        if ap_ok && tick % 10 == 0 {
            if let Some(d) = ap.read(&mut i2c) {
                AP_IR.store(d.ir as u32, Ordering::Relaxed);
                AP_PS.store(d.ps as u32, Ordering::Relaxed);
                AP_ALS.store(d.als as u32, Ordering::Relaxed);
                AP_VALID.store(true, Ordering::Relaxed);
                defmt::info!("AP3216C: ir={} ps={} als={}", d.ir, d.ps, d.als);
            }
        }
        if tick % 20 == 0 {
            RNG_LAST.store(rng.next_u32(), Ordering::Relaxed);
            let vref_raw = adc.blocking_read(&mut vref_ch, SampleTime::CYCLES640_5) as u32;
            let temp_raw = adc.blocking_read(&mut temp_ch, SampleTime::CYCLES640_5) as u32;
            ADC_VREF_RAW.store(vref_raw, Ordering::Relaxed);
            ADC_TEMP_RAW.store(temp_raw, Ordering::Relaxed);
            let ts_scaled = if vref_raw > 0 {
                temp_raw * vref_cal / vref_raw
            } else {
                0
            };
            let temp_tenths = if ts_cal2 > ts_cal1 {
                300 + ((ts_scaled as i32 - ts_cal1 as i32) * 800)
                    / (ts_cal2 as i32 - ts_cal1 as i32)
            } else {
                0
            };
            ADC_TEMP_TENTHS.store(temp_tenths, Ordering::Relaxed);
            let dv = if DAC_ENABLED.load(Ordering::Relaxed) {
                let dv = (DAC_LAST.load(Ordering::Relaxed) + 256) & 0xFFF;
                dac.set(Value::Bit12Right(dv as u16));
                DAC_LAST.store(dv, Ordering::Relaxed);
                dv
            } else {
                0
            };
            defmt::info!(
                "ADC: vref_raw={} temp_raw={} temp_tenths={} DAC={} TIM4_ticks={}",
                vref_raw,
                temp_raw,
                temp_tenths,
                dv,
                TIM4_TICKS.load(Ordering::Relaxed)
            );
        }

        // IMU 读取/遥测保持约 100ms 周期 (主循环 50ms, 每 2 轮一次; 翻页时立即刷新)
        if tick % 2 == 0 || page_changed {
        if let Some(d) = imu.read_all(&mut i2c) {
            if page == PAGE_IMU {
                if IMU_SCALED.load(Ordering::Relaxed) {
                    let ax = d.accel_x as i32 * 1000 / 16384;
                    let ay = d.accel_y as i32 * 1000 / 16384;
                    let az = d.accel_z as i32 * 1000 / 16384;
                    let gx = d.gyro_x as i32 * 2000 / 32768;
                    let gy = d.gyro_y as i32 * 2000 / 32768;
                    let gz = d.gyro_z as i32 * 2000 / 32768;
                    show_value(&mut lcd, VALUE_X, 52, format_args!("{:>7} mg", ax));
                    show_value(&mut lcd, VALUE_X, 74, format_args!("{:>7} mg", ay));
                    show_value(&mut lcd, VALUE_X, 96, format_args!("{:>7} mg", az));
                    show_value(&mut lcd, VALUE_X, 118, format_args!("{:>6} dps", gx));
                    show_value(&mut lcd, VALUE_X, 140, format_args!("{:>6} dps", gy));
                    show_value(&mut lcd, VALUE_X, 162, format_args!("{:>6} dps", gz));
                } else {
                    show_value(&mut lcd, VALUE_X, 52, format_args!("{:>7}", d.accel_x));
                    show_value(&mut lcd, VALUE_X, 74, format_args!("{:>7}", d.accel_y));
                    show_value(&mut lcd, VALUE_X, 96, format_args!("{:>7}", d.accel_z));
                    show_value(&mut lcd, VALUE_X, 118, format_args!("{:>7}", d.gyro_x));
                    show_value(&mut lcd, VALUE_X, 140, format_args!("{:>7}", d.gyro_y));
                    show_value(&mut lcd, VALUE_X, 162, format_args!("{:>7}", d.gyro_z));
                }

                let t = d.temp_tenths_c();
                let (sign, at) = if t < 0 { ("-", -t) } else { (" ", t) };
                show_value(
                    &mut lcd,
                    VALUE_X,
                    184,
                    format_args!("{}{}.{} C", sign, at / 10, at % 10),
                );
            }

            let t = d.temp_tenths_c();
            if IMU_TELEMETRY_ENABLED.load(Ordering::Relaxed) {
                // 串口遥测帧: $IMU,ax,ay,az,gx,gy,gz,temp(0.1C)\r\n
                let mut line = LineBuf::new();
                let _ = core::fmt::write(
                    &mut line,
                    format_args!(
                        "$IMU,{},{},{},{},{},{},{}\r\n",
                        d.accel_x, d.accel_y, d.accel_z, d.gyro_x, d.gyro_y, d.gyro_z, t
                    ),
                );
                let _ = uart.blocking_write(line.as_bytes());
                if let Some(net) = net_stack.as_deref_mut() {
                    let _ = net.send(line.as_bytes());
                }
            }

            defmt::info!(
                "imu ax={} ay={} az={} t={} gx={} gy={} gz={}",
                d.accel_x,
                d.accel_y,
                d.accel_z,
                t,
                d.gyro_x,
                d.gyro_y,
                d.gyro_z
            );
        }
        }
        if let Some(net) = net_stack.as_deref_mut() {
            net.poll();
            if let Some((epoch, src)) = net.take_time_sync() {
                TIME_SYNC_SRC.store(src, Ordering::Relaxed);
                let src_name = match src {
                    net::TIME_SRC_NTP => "NTP",
                    net::TIME_SRC_TCP => "TCP",
                    _ => "NET",
                };
                let cur_sec = rtc_time.now().ok().map(|dt| datetime_to_unix(&dt));
                let need_set = cur_sec.map_or(true, |c| (c - epoch).abs() >= 2);
                if need_set {
                    if let Some(utc_dt) = unix_to_datetime(epoch) {
                        match rtc.set_datetime(utc_dt) {
                            Ok(()) => {
                                let tz = TZ_OFFSET_HOURS.load(Ordering::Relaxed);
                                if let Some(local) = unix_to_datetime(epoch + tz as i64 * 3600) {
                                    let tz_sign = if tz >= 0 { "+" } else { "-" };
                                    let tz_abs = if tz >= 0 { tz } else { -tz };
                                    defmt::info!(
                                        "RTC synced by {}: UTC {} -> local {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC{}{}",
                                        src_name,
                                        epoch,
                                        local.year(),
                                        local.month(),
                                        local.day(),
                                        local.hour(),
                                        local.minute(),
                                        local.second(),
                                        tz_sign,
                                        tz_abs
                                    );
                                }
                                last_rtc_sec = 0xFF;
                                show_header_time(&mut lcd, &rtc_time);
                            }
                            Err(_) => defmt::warn!("RTC sync: set_datetime failed"),
                        }
                    }
                }
            }
            NET_NTP_STATE.store(net.ntp_state(), Ordering::Relaxed);
            NET_NTP_SOURCE.store(net.ntp_source(), Ordering::Relaxed);
            if let Some((is_v6, addr)) = net.ntp_server_info() {
                NET_NTP_IS_V6.store(is_v6, Ordering::Relaxed);
                for i in 0..16 {
                    NET_NTP_ADDR[i].store(addr[i], Ordering::Relaxed);
                }
                NET_NTP_VALID.store(true, Ordering::Relaxed);
            } else {
                NET_NTP_VALID.store(false, Ordering::Relaxed);
            }
            let connected = net.is_tcp_connected();
            let st = WIFI_STATE.load(Ordering::Relaxed);
            if connected && st != WIFI_ST_TCP {
                WIFI_STATE.store(WIFI_ST_TCP, Ordering::Relaxed);
            } else if !connected && st == WIFI_ST_TCP {
                WIFI_STATE.store(WIFI_ST_JOINED, Ordering::Relaxed);
            }
            let ip = net.local_ip();
            if ip != [0; 4] {
                for i in 0..4 {
                    NET_LOCAL_IP[i].store(ip[i], Ordering::Relaxed);
                }
                NET_IP_VALID.store(true, Ordering::Relaxed);
            }
            if let Some(v6) = net.local_ipv6() {
                for i in 0..16 {
                    NET_LOCAL_V6[i].store(v6[i], Ordering::Relaxed);
                }
                NET_LOCAL_V6_VALID.store(true, Ordering::Relaxed);
            }
            if let Some(t4) = net.target_ipv4() {
                for i in 0..4 {
                    NET_TARGET_ADDR[i].store(t4[i], Ordering::Relaxed);
                }
                NET_TARGET_IS_V6.store(false, Ordering::Relaxed);
                NET_TARGET_VALID.store(true, Ordering::Relaxed);
            } else if let Some(t6) = net.target_ipv6() {
                for i in 0..16 {
                    NET_TARGET_ADDR[i].store(t6[i], Ordering::Relaxed);
                }
                NET_TARGET_IS_V6.store(true, Ordering::Relaxed);
                NET_TARGET_VALID.store(true, Ordering::Relaxed);
            }
            NET_TX_COUNT.store(net.tx_frames, Ordering::Relaxed);
        }
        // 翻页时 draw_page 已经绘制过动态内容; 其余约每 2 轮 (100ms) 刷新一次
        if !page_changed && tick % 2 == 0 {
            if page == PAGE_NET {
                update_net_dynamic(&mut lcd, &node_cfg);
            } else if page == PAGE_DIAG {
                update_diag_dynamic(&mut lcd);
            } else if page == PAGE_IR {
                if !IR_HOLD.load(Ordering::Relaxed) {
                    update_ir_dynamic(&mut lcd);
                }
            } else if page == PAGE_PLAY {
                draw_play_dynamic(&mut lcd);
            } else if page == PAGE_REC {
                draw_rec_dynamic(&mut lcd);
            }
        }

        // TF 卡热插拔检测: 本板卡座没有 CD 引脚，靠 SPI 轮询 (约每 500ms)
        // USB MSC 活跃期间暂停轮询, 避免降速切 400kHz/抢 SD 锁拖慢 U 盘传输
        loops = loops.wrapping_add(1);
        if loops % 10 == 0 && !usb_msc::USB_ACTIVE.load(Ordering::Relaxed) {
            let mut removed = false;
            let mut inserted = false;
            {
                let mut sd = sd_mutex.lock().await;
                if sd.initialized() {
                    if sd.is_card_present() {
                        sd_miss = 0;
                    } else {
                        sd_miss = sd_miss.saturating_add(1);
                        if sd_miss >= 2 {
                            sd_miss = 0;
                            sd.invalidate();
                            removed = true;
                        }
                    }
                } else if loops % 20 == 0 && sd.init() {
                    inserted = true;
                    defmt::info!("TF card inserted");
                    handle_sd_mounted(&mut sd, &mut flash, &mut info, &mut node_cfg);
                }
            }
            if removed {
                info.sd_ok = false;
                info.sd_type = 0;
                info.sd_sectors = 0;
                info.cfg_ok = false;
                info.fw_status = FW_UNKNOWN;
                node_cfg = NodeConfig::new();
                TZ_OFFSET_HOURS.store(node_cfg.tz_offset_hours as i32, Ordering::Relaxed);
                defmt::warn!("TF card removed");
                let ast = audio::state();
                if ast == audio::STATE_PLAYING || ast == audio::STATE_PAUSED {
                    let _ = audio::send(audio::AudioCmd::Stop);
                } else if ast == audio::STATE_RECORDING {
                    let _ = audio::send(audio::AudioCmd::StopRecord);
                }
                refresh_sd_ui(&mut lcd, page, &info, &node_cfg, LED_ENABLED.load(Ordering::Relaxed));
                if page == PAGE_ZH {
                    draw_zh_page(&mut lcd);
                }
                if page == PAGE_IMG {
                    img_load_needed = true;
                }
            }
            if inserted {
                TZ_OFFSET_HOURS.store(node_cfg.tz_offset_hours as i32, Ordering::Relaxed);
                refresh_sd_ui(&mut lcd, page, &info, &node_cfg, LED_ENABLED.load(Ordering::Relaxed));
                if page == PAGE_ZH {
                    draw_zh_page(&mut lcd);
                }
                if page == PAGE_IMG {
                    img_load_needed = true;
                }
                show_header_time(&mut lcd, &rtc_time);
            }
        }

        // 无操作超时进入待机 (Stop2): USB MSC 连接期间保持运行
        let usb_active = usb_msc::USB_ACTIVE.load(Ordering::Relaxed);
        let ast = audio::state();
        let audio_active = ast == audio::STATE_PLAYING
            || ast == audio::STATE_PAUSED
            || ast == audio::STATE_RECORDING;
        if activity || usb_active || audio_active {
            last_activity = Instant::now();
        } else if last_activity.elapsed() >= Duration::from_secs(node_cfg.standby_sec.max(5) as u64) {
            defmt::info!(
                "STANDBY: idle {}s, backlight off, enter Stop2 (RTC 2s slow RGB)",
                node_cfg.standby_sec
            );
            lcd.set_backlight(false);
            let reason = standby_loop(&mut red, &mut green, &mut blue);
            lcd.set_backlight(true);
            last_activity = Instant::now();
            // 唤醒后刷新界面并丢弃唤醒瞬间的按键动作
            last_rtc_sec = 0xFF;
            draw_header(&mut lcd, page, &rtc_time);
            draw_page(&mut lcd, page, &info, &node_cfg, LED_ENABLED.load(Ordering::Relaxed));
            draw_footer(&mut lcd, page);
            if page == PAGE_IMG {
                img_load_needed = true;
            }
            wake_suppress = 2;
            let _ = KEY_EVENTS.swap(0, Ordering::Relaxed);
            defmt::info!(
                "STANDBY wake: reason=0x{:02X} (1=K0 2=K1 4=K2 8=WK_UP 10=IR_POWER)",
                reason
            );
        }

        Timer::after(Duration::from_millis(50)).await;
    }
}

/// ESP8266 网络任务: 连 WiFi -> 连桌面端 TCP -> 逐帧转发 IMU 数据
#[embassy_executor::task(pool_size = 3)]
async fn key_exti_task(mut key: ExtiInput<'static, Async>, bit: u8) {
    loop {
        key.wait_for_falling_edge().await;
        Timer::after(Duration::from_millis(30)).await;
        if key.is_low() {
            KEY_EVENTS.fetch_or(bit, Ordering::Relaxed);
        }
    }
}

#[embassy_executor::task]
async fn wwdg_task(mut wdg: WindowWatchdog<'static, embassy_stm32::peripherals::WWDG>) {
    loop {
        Timer::after(Duration::from_millis(8)).await;
        wdg.pet();
    }
}

/// UsbDevice 内部持有 `&mut dyn Handler`，embassy-usb 没有给该 trait object 加 Send 约束。
/// 实际上 Control handler 只是空标记，且整个 USB 协议栈只在 USB_EXECUTOR 单个中断执行器上运行，
/// 因此把 UsbDevice 所有权移动到该执行器是安全的（单核、无并发访问）。
struct SendUsbDevice(UsbDevice);
unsafe impl Send for SendUsbDevice {}

#[embassy_executor::task]
async fn usb_device_task(mut dev: SendUsbDevice) {
    dev.0.run().await;
}

#[embassy_executor::task]
async fn usb_msc_task(ep_out: UsbEpOut, ep_in: UsbEpIn, sd: &'static SdMutex) {
    let mut ep_out = ep_out;
    let mut ep_in = ep_in;
    usb_msc::run(&mut ep_out, &mut ep_in, sd).await;
}

#[embassy_executor::task]
async fn beep_task(mut beep: Output<'static>) {
    loop {
        BEEP_SIGNAL.wait().await;
        BEEP_SIGNAL.reset();
        beep.set_high();
        let ms = BEEP_DURATION_MS.load(Ordering::Relaxed).clamp(10, 5000);
        Timer::after(Duration::from_millis(ms as u64)).await;
        beep.set_low();
        BEEPING.store(false, Ordering::Release);
    }
}

#[embassy_executor::task]
async fn wkup_task(mut wk: ExtiInput<'static, Async>) {
    // WK_UP = PC13, 高电平有效; 也作为待机唤醒源
    loop {
        wk.wait_for_rising_edge().await;
        Timer::after(Duration::from_millis(30)).await;
        if wk.is_high() {
            WKUP_COUNT.fetch_add(1, Ordering::Relaxed);
        }
    }
}
