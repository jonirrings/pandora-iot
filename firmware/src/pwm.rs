#![allow(dead_code)]

//! 实验 9: PWM 输出 (TIM5_CH1/CH2 -> PA0/PA1 AF2, 驱动板载电机)
//! TIM2 已被 Embassy 时间驱动占用，因此使用 TIM5 CH1/CH2 复用 PA0/PA1 (AF2)，
//! 1MHz 计数 / ARR=999 -> 1kHz PWM，占空比 0..1000。
//! 控制方式: `pwm on|off|sweep|ch1 <0-1000>|ch2 <0-1000>|status`；
//! 自动扫描时与官方例程一致: 占空比在 500..1000 间往返并周期性正反转。

use core::sync::atomic::{AtomicBool, AtomicU16, Ordering};

use embassy_stm32::Peri;
use embassy_stm32::gpio::{AfType, Flex, OutputType, Speed};
use embassy_stm32::pac::TIM5;
use embassy_stm32::peripherals::{PA0, PA1, TIM5 as TIM5_PERIPH};
use embassy_stm32::time::Hertz;
use embassy_stm32::timer::Channel;
use embassy_stm32::timer::low_level::{CountingMode, OutputCompareMode, OutputPolarity, Timer};

pub const PWM_MAX: u16 = 1000;
const SWEEP_MIN: u16 = 500;
const SWEEP_STEP: u16 = 20;

pub static PWM_ENABLED: AtomicBool = AtomicBool::new(false);
pub static PWM_SWEEP: AtomicBool = AtomicBool::new(false);
pub static PWM_CH1: AtomicU16 = AtomicU16::new(0);
pub static PWM_CH2: AtomicU16 = AtomicU16::new(0);
static PWM_VAL: AtomicU16 = AtomicU16::new(SWEEP_MIN);
static PWM_UP: AtomicBool = AtomicBool::new(true);
static PWM_DIR: AtomicBool = AtomicBool::new(true);

fn write_duty(ch1: u16, ch2: u16) {
    // TIM5 是 32 位定时器，CCR 为 32 位寄存器
    let d1 = ch1.min(PWM_MAX) as u32;
    let d2 = ch2.min(PWM_MAX) as u32;
    TIM5.ccr(0).write_value(d1);
    TIM5.ccr(1).write_value(d2);
    PWM_CH1.store(d1 as u16, Ordering::Relaxed);
    PWM_CH2.store(d2 as u16, Ordering::Relaxed);
}

/// 初始化 TIM5 PWM 输出 (PA0=CH1, PA1=CH2, AF2, 推挽)
pub fn init(
    tim_peri: Peri<'static, TIM5_PERIPH>,
    pa0: Peri<'static, PA0>,
    pa1: Peri<'static, PA1>,
) {
    let mut tim = Timer::new(tim_peri);

    let mut motor_a = Flex::new(pa0);
    motor_a.set_as_af_unchecked(2, AfType::output(OutputType::PushPull, Speed::High));
    let mut motor_b = Flex::new(pa1);
    motor_b.set_as_af_unchecked(2, AfType::output(OutputType::PushPull, Speed::High));
    // 保持 AF 配置常驻 (不能 Drop 回高阻)
    core::mem::forget(motor_a);
    core::mem::forget(motor_b);

    tim.set_counting_mode(CountingMode::EdgeAlignedUp);
    tim.set_tick_freq(Hertz(1_000_000)); // 1us 计数
    tim.set_max_compare_value(PWM_MAX as u32 - 1); // 1kHz PWM
    tim.set_autoreload_preload(true);
    tim.set_output_compare_mode(Channel::Ch1, OutputCompareMode::PwmMode1);
    tim.set_output_compare_mode(Channel::Ch2, OutputCompareMode::PwmMode1);
    tim.set_output_polarity(Channel::Ch1, OutputPolarity::ActiveHigh);
    tim.set_output_polarity(Channel::Ch2, OutputPolarity::ActiveHigh);
    tim.set_output_compare_preload(Channel::Ch1, true);
    tim.set_output_compare_preload(Channel::Ch2, true);
    tim.set_compare_value(Channel::Ch1, 0u32);
    tim.set_compare_value(Channel::Ch2, 0u32);
    tim.enable_channel(Channel::Ch1, true);
    tim.enable_channel(Channel::Ch2, true);
    tim.generate_update_event();
    tim.start();
    PWM_ENABLED.store(false, Ordering::Relaxed);
    PWM_SWEEP.store(false, Ordering::Relaxed);
    PWM_CH1.store(0, Ordering::Relaxed);
    PWM_CH2.store(0, Ordering::Relaxed);
    // 保持 TIM5 时钟与 PWM 运行
    core::mem::forget(tim);
    defmt::info!("PWM TIM5 CH1/CH2 PA0/PA1 1kHz initialized");
}

/// 关闭两路 PWM (待机前或手动停止)
pub fn off() {
    PWM_ENABLED.store(false, Ordering::Relaxed);
    PWM_SWEEP.store(false, Ordering::Relaxed);
    write_duty(0, 0);
}

/// 直接设置单通道占空比 (0..1000)，同时停止自动扫描
pub fn set_ch1(val: u16) {
    PWM_SWEEP.store(false, Ordering::Relaxed);
    PWM_ENABLED.store(true, Ordering::Relaxed);
    write_duty(val, 0);
}

pub fn set_ch2(val: u16) {
    PWM_SWEEP.store(false, Ordering::Relaxed);
    PWM_ENABLED.store(true, Ordering::Relaxed);
    write_duty(0, val);
}

/// 启动官方例程式的正反转 PWM 自动扫描
pub fn start_sweep() {
    PWM_VAL.store(SWEEP_MIN, Ordering::Relaxed);
    PWM_UP.store(true, Ordering::Relaxed);
    PWM_DIR.store(true, Ordering::Relaxed);
    PWM_ENABLED.store(true, Ordering::Relaxed);
    PWM_SWEEP.store(true, Ordering::Relaxed);
    write_duty(SWEEP_MIN, 0);
}

/// 主循环每 50ms 调用一次，推进自动扫描 (500..1000 往返，到 500 时切换方向)
pub fn tick() {
    if !PWM_ENABLED.load(Ordering::Relaxed) || !PWM_SWEEP.load(Ordering::Relaxed) {
        return;
    }
    let mut val = PWM_VAL.load(Ordering::Relaxed);
    let mut up = PWM_UP.load(Ordering::Relaxed);
    let mut dir = PWM_DIR.load(Ordering::Relaxed);
    if up {
        val = val.saturating_add(SWEEP_STEP);
        if val >= PWM_MAX {
            val = PWM_MAX;
            up = false;
        }
    } else {
        val = val.saturating_sub(SWEEP_STEP);
        if val <= SWEEP_MIN {
            val = SWEEP_MIN;
            up = true;
            dir = !dir;
        }
    }
    PWM_VAL.store(val, Ordering::Relaxed);
    PWM_UP.store(up, Ordering::Relaxed);
    PWM_DIR.store(dir, Ordering::Relaxed);
    if dir {
        write_duty(val, 0);
    } else {
        write_duty(0, val);
    }
}

pub fn enabled() -> bool {
    PWM_ENABLED.load(Ordering::Relaxed)
}

pub fn sweeping() -> bool {
    PWM_SWEEP.load(Ordering::Relaxed)
}

pub fn ch1() -> u16 {
    PWM_CH1.load(Ordering::Relaxed)
}

pub fn ch2() -> u16 {
    PWM_CH2.load(Ordering::Relaxed)
}

/// 供 IR 发射模块使用的 TIM5 微秒计数器 (1us/tick, ARR=999 周期 1ms)
#[inline]
pub fn tim5_us_now() -> u32 {
    TIM5.cnt().read()
}
