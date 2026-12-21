#![allow(dead_code)]

//! 低功耗待机/STOP2 时钟恢复、TIM4 秒计数与 RGB 指示中断。

use core::sync::atomic::Ordering;

use embassy_stm32::gpio::Output;
use embassy_stm32::interrupt::typelevel::{EXTI1, EXTI9_5, EXTI15_10, Handler, Interrupt, RTC_WKUP, TIM2, TIM4};
use embassy_stm32::pac::exti::regs::Lines;

use crate::ir;
use crate::state::*;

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

pub(crate) fn iwdg_pet_hw() {
    embassy_stm32::pac::IWDG.kr().write(|w| {
        w.set_key(embassy_stm32::pac::iwdg::vals::Key::RESET);
    });
}

/// 用 TIM4 (10kHz, 100us 计数) 做短暂精确延时, 用于待机慢闪与红外帧等待
pub(crate) fn tim4_delay_ms(ms: u32) {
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
pub(crate) fn read_wake_keys() -> u8 {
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
pub(crate) fn configure_standby_exti1() {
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
pub(crate) fn rtc_wakeup_enable() {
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

pub(crate) fn rtc_wakeup_disable() {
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
pub(crate) fn restore_clocks_after_stop() {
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
pub(crate) fn stop2_wfi() {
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
pub(crate) fn standby_loop(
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

