#![allow(dead_code)]

//! USMART 命令行解析与执行 (USART1 调试口 + USB CDC ACM)，
//! 包含音频/页面/外设控制以及 FAT32 文件系统命令 (ls/stat/rm/rmdir/df)。

use embassy_stm32::dac::{DacChannel, Value};
use embassy_stm32::flash::{Blocking as FlashBlocking, Flash};
use embassy_stm32::gpio::Output;
use embassy_stm32::mode::Blocking;
use embassy_stm32::usart::UartTx;

use crate::audio;
use crate::dma_test;
use crate::dsp;
use crate::eeprom;
use crate::es8388;
use crate::fat32::Fat32;
use crate::i2c_bitbang::BitI2c;
use crate::ir;
use crate::ir_tx;
use crate::lcd::Lcd;
use crate::net;
use crate::pwm;
use crate::state::*;
use crate::ui;

pub(crate) struct ShellCtx<'a> {
    pub uart: &'a mut UartTx<'static, Blocking>,
    pub i2c: &'a mut BitI2c,
    pub dac: &'a mut DacChannel<'static, Blocking>,
    pub red: &'a mut Output<'static>,
    pub green: &'a mut Output<'static>,
    pub blue: &'a mut Output<'static>,
    pub lcd: &'a mut Lcd,
    pub sd_mutex: &'static SdMutex,
    pub net_stack: &'a mut Option<&'static mut net::NetStack>,
    pub info: &'a mut SysInfo,
    pub page: &'a mut u8,
    pub page_changed: &'a mut bool,
    pub footer_changed: &'a mut bool,
    pub led_changed: &'a mut bool,
    /// 输入来源: false=USART1, true=USB CDC ACM；回复/回显只返回来源通道
    pub from_usb: bool,
    /// 内部 Flash (EEPROM 实验 24)
    pub flash: &'a mut Flash<'static, FlashBlocking>,
    /// DMA1_CH1 存储器测试 (实验 17)
    pub dma: &'a mut dma_test::DmaTester,
    /// PB0 红外发射 (实验 22)
    pub ir_tx: &'a mut ir_tx::IrTx,
}

#[derive(Clone, Copy)]
pub(crate) enum ConsoleCmd<'a> {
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
    WifiJoin,
    WifiStatus,
    PwmOn,
    PwmOff,
    PwmCh1(u16),
    PwmCh2(u16),
    PwmStatus,
    Dma(u32),
    IrTx(u8, u8),
    IrStatus,
    IrClear,
    EeRead,
    EeWrite(&'a str),
    EeClear,
    Dsp,
    Ls(&'a str),
    Stat(&'a str),
    Rm(&'a str),
    Rmdir(&'a str),
    Df,
    Unknown,
}

pub(crate) fn parse_uint(s: &str) -> Option<u32> {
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

pub(crate) fn parse_console_cmd<'a>(line: &'a str) -> ConsoleCmd<'a> {
    let mut it = line.split_whitespace();
    let cmd = it.next().unwrap_or("");
    let arg = it.next().unwrap_or("");
    let arg2 = it.next().unwrap_or("");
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
    } else if cmd.eq_ignore_ascii_case("ls") || cmd.eq_ignore_ascii_case("dir") {
        ConsoleCmd::Ls(arg)
    } else if cmd.eq_ignore_ascii_case("stat") {
        ConsoleCmd::Stat(arg)
    } else if cmd.eq_ignore_ascii_case("rm") || cmd.eq_ignore_ascii_case("del") {
        ConsoleCmd::Rm(arg)
    } else if cmd.eq_ignore_ascii_case("rmdir") {
        ConsoleCmd::Rmdir(arg)
    } else if cmd.eq_ignore_ascii_case("df") || cmd.eq_ignore_ascii_case("free") {
        ConsoleCmd::Df
    } else if cmd.eq_ignore_ascii_case("wifi") {
        if arg.eq_ignore_ascii_case("join") || arg.eq_ignore_ascii_case("connect") {
            ConsoleCmd::WifiJoin
        } else {
            ConsoleCmd::WifiStatus
        }
    } else if cmd.eq_ignore_ascii_case("pwm") {
        if arg.is_empty() || arg.eq_ignore_ascii_case("status") {
            ConsoleCmd::PwmStatus
        } else if arg.eq_ignore_ascii_case("on")
            || arg.eq_ignore_ascii_case("sweep")
            || arg.eq_ignore_ascii_case("start")
        {
            ConsoleCmd::PwmOn
        } else if arg.eq_ignore_ascii_case("off") || arg.eq_ignore_ascii_case("stop") {
            ConsoleCmd::PwmOff
        } else if arg.eq_ignore_ascii_case("ch1") {
            match parse_uint(arg2) {
                Some(n) => ConsoleCmd::PwmCh1(n.min(1000) as u16),
                None => ConsoleCmd::Unknown,
            }
        } else if arg.eq_ignore_ascii_case("ch2") {
            match parse_uint(arg2) {
                Some(n) => ConsoleCmd::PwmCh2(n.min(1000) as u16),
                None => ConsoleCmd::Unknown,
            }
        } else {
            ConsoleCmd::Unknown
        }
    } else if cmd.eq_ignore_ascii_case("dma") {
        let n = parse_uint(arg).unwrap_or(128).clamp(1, 256);
        ConsoleCmd::Dma(n)
    } else if cmd.eq_ignore_ascii_case("ir") {
        if arg.eq_ignore_ascii_case("clear") || arg.eq_ignore_ascii_case("reset") {
            ConsoleCmd::IrClear
        } else {
            ConsoleCmd::IrStatus
        }
    } else if cmd.eq_ignore_ascii_case("irtx") {
        let key = parse_uint(arg).unwrap_or(162).min(255) as u8;
        let rep = parse_uint(arg2).unwrap_or(0).min(4) as u8;
        ConsoleCmd::IrTx(key, rep)
    } else if cmd.eq_ignore_ascii_case("ee") || cmd.eq_ignore_ascii_case("eeprom") {
        if arg.is_empty() || arg.eq_ignore_ascii_case("read") {
            ConsoleCmd::EeRead
        } else if arg.eq_ignore_ascii_case("clear") || arg.eq_ignore_ascii_case("erase") {
            ConsoleCmd::EeClear
        } else if arg.eq_ignore_ascii_case("write") {
            let trimmed = line.trim();
            let after_cmd = trimmed.get(cmd.len()..).unwrap_or("").trim_start();
            let after_arg = after_cmd.get(arg.len()..).unwrap_or("").trim_start();
            ConsoleCmd::EeWrite(after_arg)
        } else {
            ConsoleCmd::Unknown
        }
    } else if cmd.eq_ignore_ascii_case("dsp") {
        ConsoleCmd::Dsp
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

/// 回显命令行输入字节到来源通道 (UART1 或 USB CDC ACM)
pub(crate) fn echo_bytes(uart: &mut UartTx<'static, Blocking>, from_usb: bool, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    if from_usb {
        crate::usb_cdc::send_bytes(bytes);
    } else {
        let _ = uart.blocking_write(bytes);
    }
}

pub(crate) fn console_reply(uart: &mut UartTx<'static, Blocking>, from_usb: bool, s: &str) {
    if from_usb {
        crate::usb_cdc::send_line(s);
    } else {
        let _ = uart.blocking_write(s.as_bytes());
        let _ = uart.blocking_write(b"\r\n");
    }
    crate::wwdg_pet();
}

fn fmt_size(size: u32, out: &mut LineBuf) {
    let _ = core::fmt::write(out, format_args!("{}", size));
}

async fn cmd_fs(ctx: &mut ShellCtx<'_>, cmd: ConsoleCmd<'_>) {
    let from_usb = ctx.from_usb;
    if !ctx.info.sd_ok {
        console_reply(ctx.uart, from_usb, "ERR TF not ready");
        return;
    }
    let mut sd = ctx.sd_mutex.lock().await;
    let Some(fs) = Fat32::mount(&mut sd) else {
        console_reply(ctx.uart, from_usb, "ERR FAT32 mount failed");
        return;
    };
    match cmd {
        ConsoleCmd::Ls(arg) => {
            let path = if arg.is_empty() { "" } else { arg };
            let mut count = 0u32;
            let res = fs.list_dir(&mut sd, path, |name, size, attr| {
                let mut lb = LineBuf::new();
                if attr & 0x10 != 0 {
                    let _ = core::fmt::write(&mut lb, format_args!("<DIR>            {}", name));
                } else {
                    let _ = core::fmt::write(&mut lb, format_args!("<FILE> {:>9} {}", size, name));
                }
                console_reply(ctx.uart, from_usb, lb.as_str());
                count += 1;
            });
            match res {
                Some(n) => {
                    let mut lb = LineBuf::new();
                    let _ = core::fmt::write(&mut lb, format_args!("OK ls {} entries", n));
                    console_reply(ctx.uart, from_usb, lb.as_str());
                }
                None => {
                    console_reply(ctx.uart, from_usb, "ERR list failed");
                }
            }
            let _ = count;
        }
        ConsoleCmd::Stat(arg) => {
            let p = arg.trim().trim_matches('/');
            if p.is_empty() {
                console_reply(ctx.uart, from_usb, "ERR path");
                return;
            }
            match fs.find_path_any(&mut sd, p) {
                Some(f) => {
                    let mut lb = LineBuf::new();
                    let kind = if f.attr & 0x10 != 0 { "dir" } else { "file" };
                    let _ = core::fmt::write(
                        &mut lb,
                        format_args!(
                            "OK {} kind={} size={} cluster={} attr=0x{:02X}",
                            p, kind, f.size, f.cluster, f.attr
                        ),
                    );
                    console_reply(ctx.uart, from_usb, lb.as_str());
                }
                None => {
                    let mut lb = LineBuf::new();
                    let _ = core::fmt::write(&mut lb, format_args!("ERR not found: {}", p));
                    console_reply(ctx.uart, from_usb, lb.as_str());
                }
            }
        }
        ConsoleCmd::Rm(arg) => {
            let p = arg.trim().trim_matches('/');
            if p.is_empty() {
                console_reply(ctx.uart, from_usb, "ERR path");
                return;
            }
            let ast = audio::state();
            if ast == audio::STATE_PLAYING
                || ast == audio::STATE_PAUSED
                || ast == audio::STATE_RECORDING
            {
                console_reply(ctx.uart, from_usb, "ERR audio busy");
                return;
            }
            match fs.delete_file(&mut sd, p) {
                Ok(()) => {
                    let mut lb = LineBuf::new();
                    let _ = core::fmt::write(&mut lb, format_args!("OK rm {}", p));
                    console_reply(ctx.uart, from_usb, lb.as_str());
                }
                Err(()) => {
                    let mut lb = LineBuf::new();
                    let _ = core::fmt::write(&mut lb, format_args!("ERR rm failed: {}", p));
                    console_reply(ctx.uart, from_usb, lb.as_str());
                }
            }
        }
        ConsoleCmd::Rmdir(arg) => {
            let p = arg.trim().trim_matches('/');
            if p.is_empty() {
                console_reply(ctx.uart, from_usb, "ERR path");
                return;
            }
            match fs.delete_dir(&mut sd, p) {
                Ok(()) => {
                    let mut lb = LineBuf::new();
                    let _ = core::fmt::write(&mut lb, format_args!("OK rmdir {}", p));
                    console_reply(ctx.uart, from_usb, lb.as_str());
                }
                Err(()) => {
                    let mut lb = LineBuf::new();
                    let _ = core::fmt::write(
                        &mut lb,
                        format_args!("ERR rmdir failed (non-empty?): {}", p),
                    );
                    console_reply(ctx.uart, from_usb, lb.as_str());
                }
            }
        }
        ConsoleCmd::Df => match fs.free_clusters(&mut sd) {
            Some((free, total)) => {
                let sec_per_cluster = fs.sectors_per_cluster as u64;
                let free_mb = free as u64 * sec_per_cluster / 2048;
                let total_mb = total as u64 * sec_per_cluster / 2048;
                let mut lb = LineBuf::new();
                let _ = core::fmt::write(
                    &mut lb,
                    format_args!(
                        "OK df free={}MB total={}MB clusters free={} total={} spc={}",
                        free_mb, total_mb, free, total, fs.sectors_per_cluster
                    ),
                );
                console_reply(ctx.uart, from_usb, lb.as_str());
            }
            None => console_reply(ctx.uart, from_usb, "ERR df failed"),
        },
        _ => {}
    }
}

/// 执行一行命令行，返回解析出的命令是否有效
pub(crate) async fn execute(ctx: &mut ShellCtx<'_>, line: &str) {
    let from_usb = ctx.from_usb;
    let cmd = parse_console_cmd(line);
    match cmd {
        ConsoleCmd::Help => {
            console_reply(ctx.uart, from_usb, "USMART commands:");
            console_reply(ctx.uart, from_usb, " help | status | page <1-15|next|prev>");
            console_reply(
                ctx.uart,
                from_usb,
                " vol <0-33|+|-> | play [n] | pause | stop | next | lastrec",
            );
            console_reply(
                ctx.uart,
                from_usb,
                " rec [start|stop] | led on|off|auto|red|green|blue",
            );
            console_reply(
                ctx.uart,
                from_usb,
                " dac on|off|step | beep [ms] | ntp | ping",
            );
            console_reply(ctx.uart, from_usb, " imu on|off|raw|scaled");
            console_reply(ctx.uart, from_usb, " wifi [join|status]");
            console_reply(
                ctx.uart,
                from_usb,
                " pwm on|off|sweep|ch1 <0-1000>|ch2 <0-1000>|status",
            );
            console_reply(
                ctx.uart,
                from_usb,
                " dma [bytes<=256] | dsp | ir [clear] | irtx [key] [rep<=4]",
            );
            console_reply(ctx.uart, from_usb, " ee [read|write <text>|clear]");
            console_reply(
                ctx.uart,
                from_usb,
                " ls [dir] | stat <path> | rm <file> | rmdir <dir> | df",
            );
        }
        ConsoleCmd::Status => {
            let mut lb = LineBuf::new();
            let _ = core::fmt::write(
                &mut lb,
                format_args!(
                    "page={}/{} vol={} audio={} sd={}",
                    *ctx.page + 1,
                    PAGE_COUNT,
                    AUDIO_VOLUME.load(core::sync::atomic::Ordering::Relaxed),
                    audio::state(),
                    if ctx.info.sd_ok { 1 } else { 0 }
                ),
            );
            console_reply(ctx.uart, from_usb, lb.as_str());
        }
        ConsoleCmd::Page(t) => {
            ui::request_page(ctx.page, ctx.page_changed, t);
            *ctx.footer_changed = true;
        }
        ConsoleCmd::NextPage => {
            let t = (*ctx.page + 1) % PAGE_COUNT;
            ui::request_page(ctx.page, ctx.page_changed, t);
            *ctx.footer_changed = true;
        }
        ConsoleCmd::PrevPage => {
            let t = if *ctx.page == 0 {
                PAGE_COUNT - 1
            } else {
                *ctx.page - 1
            };
            ui::request_page(ctx.page, ctx.page_changed, t);
            *ctx.footer_changed = true;
        }
        ConsoleCmd::VolSet(v) => {
            AUDIO_VOLUME.store(v.min(33), core::sync::atomic::Ordering::Relaxed);
            let _ = es8388::set_volume(ctx.i2c, v.min(33));
            *ctx.footer_changed = true;
            if *ctx.page == PAGE_PLAY {
                ui::draw_play_volume(ctx.lcd);
            }
            console_reply(ctx.uart, from_usb, "OK vol");
        }
        ConsoleCmd::VolStep(d) => {
            ui::adjust_volume(ctx.i2c, d);
            *ctx.footer_changed = true;
            if *ctx.page == PAGE_PLAY {
                ui::draw_play_volume(ctx.lcd);
            }
            console_reply(ctx.uart, from_usb, "OK vol");
        }
        ConsoleCmd::Play(t) => {
            let st = audio::state();
            if st == audio::STATE_PLAYING
                || st == audio::STATE_PAUSED
                || st == audio::STATE_RECORDING
            {
                let _ = audio::send(audio::AudioCmd::Stop);
            }
            if es8388::configure_playback(
                ctx.i2c,
                AUDIO_VOLUME.load(core::sync::atomic::Ordering::Relaxed),
            ) {
                let track = if t == 255 { audio::track() } else { t };
                let _ = audio::send(audio::AudioCmd::StartPlay(track));
                console_reply(ctx.uart, from_usb, "OK play");
            } else {
                console_reply(ctx.uart, from_usb, "ERR es8388");
            }
        }
        ConsoleCmd::Pause => {
            let _ = audio::send(audio::AudioCmd::TogglePause);
            console_reply(ctx.uart, from_usb, "OK pause-toggle");
        }
        ConsoleCmd::Stop => {
            if audio::state() == audio::STATE_RECORDING {
                let _ = audio::send(audio::AudioCmd::StopRecord);
            } else {
                let _ = audio::send(audio::AudioCmd::Stop);
            }
            console_reply(ctx.uart, from_usb, "OK stop");
        }
        ConsoleCmd::NextTrack => {
            let _ = audio::send(audio::AudioCmd::NextTrack);
            console_reply(ctx.uart, from_usb, "OK next");
        }
        ConsoleCmd::LastRec => {
            if es8388::configure_playback(
                ctx.i2c,
                AUDIO_VOLUME.load(core::sync::atomic::Ordering::Relaxed),
            ) {
                let _ = audio::send(audio::AudioCmd::StartPlayLastRecord);
                console_reply(ctx.uart, from_usb, "OK lastrec");
            } else {
                console_reply(ctx.uart, from_usb, "ERR es8388");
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
                if st == audio::STATE_PLAYING
                    || st == audio::STATE_PAUSED
                    || st == audio::STATE_RECORDING
                {
                    let _ = audio::send(audio::AudioCmd::Stop);
                }
                if es8388::configure_record(ctx.i2c) {
                    let _ = audio::send(audio::AudioCmd::StartRecord);
                    console_reply(ctx.uart, from_usb, "OK rec start");
                } else {
                    console_reply(ctx.uart, from_usb, "ERR es8388");
                }
            } else {
                let _ = audio::send(audio::AudioCmd::StopRecord);
                console_reply(ctx.uart, from_usb, "OK rec stop");
            }
        }
        ConsoleCmd::LedOn | ConsoleCmd::LedOff => {
            let on = matches!(cmd, ConsoleCmd::LedOn);
            LED_ENABLED.store(on, core::sync::atomic::Ordering::Relaxed);
            ui::apply_rgb(
                ctx.red,
                ctx.green,
                ctx.blue,
                on,
                LED_MODE.load(core::sync::atomic::Ordering::Relaxed),
            );
            *ctx.led_changed = true;
            *ctx.footer_changed = true;
            console_reply(
                ctx.uart,
                from_usb,
                if on { "OK led on" } else { "OK led off" },
            );
        }
        ConsoleCmd::LedMode(m) => {
            LED_MODE.store(m, core::sync::atomic::Ordering::Relaxed);
            ui::apply_rgb(
                ctx.red,
                ctx.green,
                ctx.blue,
                LED_ENABLED.load(core::sync::atomic::Ordering::Relaxed),
                m,
            );
            *ctx.led_changed = true;
            *ctx.footer_changed = true;
            console_reply(ctx.uart, from_usb, "OK led mode");
        }
        ConsoleCmd::DacOn | ConsoleCmd::DacOff => {
            let on = matches!(cmd, ConsoleCmd::DacOn);
            DAC_ENABLED.store(on, core::sync::atomic::Ordering::Relaxed);
            if !on {
                ctx.dac.set(Value::Bit12Right(0));
                DAC_LAST.store(0, core::sync::atomic::Ordering::Relaxed);
            }
            *ctx.footer_changed = true;
            if *ctx.page == PAGE_DIAG {
                ui::update_diag_dynamic(ctx.lcd);
            }
            console_reply(
                ctx.uart,
                from_usb,
                if on { "OK dac on" } else { "OK dac off" },
            );
        }
        ConsoleCmd::DacStep => {
            if DAC_ENABLED.load(core::sync::atomic::Ordering::Relaxed) {
                let dv = (DAC_LAST.load(core::sync::atomic::Ordering::Relaxed) + 512) & 0xFFF;
                ctx.dac.set(Value::Bit12Right(dv as u16));
                DAC_LAST.store(dv, core::sync::atomic::Ordering::Relaxed);
                if *ctx.page == PAGE_DIAG {
                    ui::update_diag_dynamic(ctx.lcd);
                }
                console_reply(ctx.uart, from_usb, "OK dac step");
            } else {
                console_reply(ctx.uart, from_usb, "ERR dac off");
            }
        }
        ConsoleCmd::Beep(ms) => {
            if ui::trigger_beep_ms(ms) {
                console_reply(ctx.uart, from_usb, "OK beep");
            } else {
                console_reply(ctx.uart, from_usb, "ERR beeping");
            }
        }
        ConsoleCmd::Ntp => {
            if let Some(net) = ctx.net_stack.as_deref_mut() {
                net.request_ntp_sync();
                console_reply(ctx.uart, from_usb, "OK ntp");
            } else {
                console_reply(ctx.uart, from_usb, "ERR net not ready");
            }
        }
        ConsoleCmd::Ping => {
            if let Some(net) = ctx.net_stack.as_deref_mut() {
                let ok = net.send(b"$PING\r\n");
                net.poll();
                console_reply(
                    ctx.uart,
                    from_usb,
                    if ok {
                        "OK ping sent"
                    } else {
                        "ERR tcp not connected"
                    },
                );
            } else {
                console_reply(ctx.uart, from_usb, "ERR net not ready");
            }
        }
        ConsoleCmd::ImuTelem(on) => {
            IMU_TELEMETRY_ENABLED.store(on, core::sync::atomic::Ordering::Relaxed);
            *ctx.footer_changed = true;
            console_reply(
                ctx.uart,
                from_usb,
                if on {
                    "OK imu telemetry on"
                } else {
                    "OK imu telemetry off"
                },
            );
        }
        ConsoleCmd::ImuScaled(sc) => {
            IMU_SCALED.store(sc, core::sync::atomic::Ordering::Relaxed);
            *ctx.footer_changed = true;
            console_reply(
                ctx.uart,
                from_usb,
                if sc { "OK imu scaled" } else { "OK imu raw" },
            );
        }
        ConsoleCmd::WifiJoin => {
            let st = WIFI_STATE.load(core::sync::atomic::Ordering::Relaxed);
            if st == WIFI_ST_JOINED || st == WIFI_ST_TCP {
                console_reply(ctx.uart, from_usb, "OK wifi already joined");
            } else if st == WIFI_ST_JOINING {
                console_reply(ctx.uart, from_usb, "OK wifi joining...");
            } else if st == WIFI_ST_READY {
                WIFI_JOIN_REQ.store(true, core::sync::atomic::Ordering::Relaxed);
                console_reply(ctx.uart, from_usb, "OK wifi join requested");
            } else {
                let mut lb = LineBuf::new();
                let _ = core::fmt::write(
                    &mut lb,
                    format_args!(
                        "ERR wifi not ready state={} err={}",
                        st as u32,
                        WIFI_LAST_ERR.load(core::sync::atomic::Ordering::Relaxed)
                    ),
                );
                console_reply(ctx.uart, from_usb, lb.as_str());
            }
        }
        ConsoleCmd::WifiStatus => {
            let st = WIFI_STATE.load(core::sync::atomic::Ordering::Relaxed);
            let mut lb = LineBuf::new();
            let state = match st {
                WIFI_ST_NONE => "INIT",
                WIFI_ST_INIT_FAIL => "FAIL",
                WIFI_ST_READY => "READY",
                WIFI_ST_JOINING => "JOINING",
                WIFI_ST_JOINED => "JOINED",
                WIFI_ST_TCP => "TCP",
                _ => "?",
            };
            let _ = core::fmt::write(
                &mut lb,
                format_args!(
                    "wifi state={} err={} tx={}",
                    state,
                    WIFI_LAST_ERR.load(core::sync::atomic::Ordering::Relaxed),
                    NET_TX_COUNT.load(core::sync::atomic::Ordering::Relaxed)
                ),
            );
            console_reply(ctx.uart, from_usb, lb.as_str());
        }
        ConsoleCmd::PwmOn => {
            pwm::start_sweep();
            console_reply(ctx.uart, from_usb, "OK pwm sweep 1kHz 500..1000");
        }
        ConsoleCmd::PwmOff => {
            pwm::off();
            console_reply(ctx.uart, from_usb, "OK pwm off");
        }
        ConsoleCmd::PwmCh1(v) => {
            pwm::set_ch1(v);
            let mut lb = LineBuf::new();
            let _ = core::fmt::write(&mut lb, format_args!("OK pwm ch1={} ch2=0", pwm::ch1()));
            console_reply(ctx.uart, from_usb, lb.as_str());
        }
        ConsoleCmd::PwmCh2(v) => {
            pwm::set_ch2(v);
            let mut lb = LineBuf::new();
            let _ = core::fmt::write(&mut lb, format_args!("OK pwm ch1=0 ch2={}", pwm::ch2()));
            console_reply(ctx.uart, from_usb, lb.as_str());
        }
        ConsoleCmd::PwmStatus => {
            let mut lb = LineBuf::new();
            let _ = core::fmt::write(
                &mut lb,
                format_args!(
                    "pwm={} sweep={} ch1={} ch2={} freq=1kHz",
                    if pwm::enabled() { 1 } else { 0 },
                    if pwm::sweeping() { 1 } else { 0 },
                    pwm::ch1(),
                    pwm::ch2()
                ),
            );
            console_reply(ctx.uart, from_usb, lb.as_str());
        }
        ConsoleCmd::Dma(bytes) => {
            let (ok, us) = ctx.dma.run(bytes as usize);
            let mut lb = LineBuf::new();
            let _ = core::fmt::write(
                &mut lb,
                format_args!(
                    "OK dma tx bytes={} ok={} us={}",
                    bytes,
                    if ok { 1 } else { 0 },
                    us
                ),
            );
            console_reply(ctx.uart, from_usb, lb.as_str());
        }
        ConsoleCmd::IrTx(key, rep) => {
            ctx.ir_tx.send_nec(0, key, rep);
            let mut lb = LineBuf::new();
            let _ = core::fmt::write(
                &mut lb,
                format_args!("OK irtx addr=0 key={} repeats={}", key, rep),
            );
            console_reply(ctx.uart, from_usb, lb.as_str());
        }
        ConsoleCmd::IrStatus => {
            let st = ir::status();
            let mut lb = LineBuf::new();
            if st.seen {
                let _ = core::fmt::write(
                    &mut lb,
                    format_args!(
                        "ir seen=1 addr={} key={} nec=0x{:02X} sym={} rep={} total={} irtx={} lasttx={}",
                        st.addr,
                        st.key,
                        st.nec_cmd,
                        st.symbol,
                        st.repeat,
                        st.total,
                        ir_tx::count(),
                        ir_tx::last_key()
                    ),
                );
            } else {
                let _ = core::fmt::write(
                    &mut lb,
                    format_args!(
                        "ir seen=0 total={} irtx={} lasttx={}",
                        st.total,
                        ir_tx::count(),
                        ir_tx::last_key()
                    ),
                );
            }
            console_reply(ctx.uart, from_usb, lb.as_str());
        }
        ConsoleCmd::IrClear => {
            ir::reset_stats();
            console_reply(ctx.uart, from_usb, "OK ir stats cleared");
        }
        ConsoleCmd::EeRead => match eeprom::read(ctx.flash) {
            Some((len, data)) => {
                let txt = eeprom::format_text(len, &data);
                let mut lb = LineBuf::new();
                let _ = core::fmt::write(
                    &mut lb,
                    format_args!("OK ee len={} data={}", len, txt.as_str()),
                );
                console_reply(ctx.uart, from_usb, lb.as_str());
            }
            None => console_reply(ctx.uart, from_usb, "OK ee empty"),
        },
        ConsoleCmd::EeWrite(text) => match eeprom::write(ctx.flash, text.as_bytes()) {
            Ok(len) => {
                let mut lb = LineBuf::new();
                let _ = core::fmt::write(&mut lb, format_args!("OK ee write len={}", len));
                console_reply(ctx.uart, from_usb, lb.as_str());
            }
            Err(()) => console_reply(ctx.uart, from_usb, "ERR ee write failed"),
        },
        ConsoleCmd::EeClear => {
            if eeprom::clear(ctx.flash) {
                console_reply(ctx.uart, from_usb, "OK ee clear");
            } else {
                console_reply(ctx.uart, from_usb, "ERR ee clear failed");
            }
        }
        ConsoleCmd::Dsp => {
            let r = dsp::run();
            let mut l1 = LineBuf::new();
            let _ = core::fmt::write(
                &mut l1,
                format_args!(
                    "OK dsp fft128 us={} p1=bin{}/{}Hz/{}",
                    r.fft_us, r.peaks[0].bin, r.peaks[0].freq_hz, r.peaks[0].mag
                ),
            );
            console_reply(ctx.uart, from_usb, l1.as_str());
            let mut l2 = LineBuf::new();
            let _ = core::fmt::write(
                &mut l2,
                format_args!(
                    "dsp peaks p2=bin{}/{}Hz/{} p3=bin{}/{}Hz/{}",
                    r.peaks[1].bin,
                    r.peaks[1].freq_hz,
                    r.peaks[1].mag,
                    r.peaks[2].bin,
                    r.peaks[2].freq_hz,
                    r.peaks[2].mag
                ),
            );
            console_reply(ctx.uart, from_usb, l2.as_str());
            let mut l3 = LineBuf::new();
            let _ = core::fmt::write(
                &mut l3,
                format_args!(
                    "dsp fir dc={} alt={} ok={}",
                    r.fir_dc,
                    r.fir_alt,
                    if r.fir_ok { 1 } else { 0 }
                ),
            );
            console_reply(ctx.uart, from_usb, l3.as_str());
        }
        ConsoleCmd::Ls(_) | ConsoleCmd::Stat(_) | ConsoleCmd::Rmdir(_) | ConsoleCmd::Df => {
            cmd_fs(ctx, cmd).await;
        }
        ConsoleCmd::Rm(_) => {
            cmd_fs(ctx, cmd).await;
        }
        ConsoleCmd::Unknown => {
            console_reply(ctx.uart, from_usb, "ERR unknown cmd (help)");
        }
    }
}
