#![allow(dead_code)]

//! LCD 页面绘制、页眉页脚、时间换算与音视频/图片页面刷新。

use core::sync::atomic::Ordering;

use embassy_stm32::gpio::Output;
use embassy_stm32::rtc::{DateTime, DayOfWeek, RtcTimeProvider};

use crate::audio;
use crate::config::NodeConfig;
use crate::dma_test;
use crate::dsp;
use crate::eeprom;
use crate::es8388;
use crate::font_zh;
use crate::i2c_bitbang::BitI2c;
use crate::ir;
use crate::ir_tx;
use crate::lcd::{
    COLOR_BLACK, COLOR_CYAN, COLOR_GREEN, COLOR_HEADER_BG, COLOR_MAGENTA, COLOR_RED, COLOR_WHITE,
    COLOR_YELLOW, LCD_HEIGHT, LCD_WIDTH, Lcd,
};
use crate::net;
use crate::picture;
use crate::pwm;
use crate::state::*;

/// 启动进度界面: 标题 + 逐行显示硬件初始化状态
pub(crate) fn boot_begin(lcd: &mut Lcd) {
    lcd.fill_rect(0, 0, LCD_WIDTH - 1, LCD_HEIGHT - 1, COLOR_BLACK);
    lcd.show_string(8, 4, "Pandora IoT Init", COLOR_YELLOW, COLOR_BLACK);
}

pub(crate) fn boot_item(lcd: &mut Lcd, idx: u16, label: &str, status: &str, color: u16) {
    let y = 24 + idx * 17;
    lcd.fill_rect(0, y, LCD_WIDTH - 1, y + 16, COLOR_BLACK);
    lcd.show_string(8, y, label, COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(120, y, status, color, COLOR_BLACK);
}

/// 用固定宽度格式在 LCD 上显示一个数值
pub(crate) fn show_value(lcd: &mut Lcd, x: u16, y: u16, args: core::fmt::Arguments) {
    let mut lb = LineBuf::new();
    let _ = core::fmt::write(&mut lb, args);
    lcd.show_string(x, y, lb.as_str(), COLOR_YELLOW, COLOR_BLACK);
}

pub(crate) fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = y as i64 - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = ((m as i64) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub(crate) fn civil_from_days(z: i64) -> (i32, u32, u32) {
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

pub(crate) fn weekday_from_days(days: i64) -> DayOfWeek {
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

pub(crate) fn unix_to_datetime(secs: i64) -> Option<DateTime> {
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

pub(crate) fn datetime_to_unix(dt: &DateTime) -> i64 {
    let days = days_from_civil(dt.year() as i32, dt.month() as u32, dt.day() as u32);
    days * 86400 + dt.hour() as i64 * 3600 + dt.minute() as i64 * 60 + dt.second() as i64
}

/// 标题栏时间: RTC 存 UTC, 按配置时区换算为本地时间并显示 UTC±N 标记
/// 布局: [日期时间 19 字符 x4..155] [UTC±N x160..207] [页码 x212..235]
pub(crate) fn show_header_time(lcd: &mut Lcd, rtc: &RtcTimeProvider) {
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
pub(crate) fn show_page_indicator(lcd: &mut Lcd, page: u8, clear_area: bool) {
    if clear_area {
        lcd.fill_rect(200, 0, LCD_WIDTH - 1, 23, COLOR_HEADER_BG);
    }
    let mut lb = LineBuf::new();
    let _ = core::fmt::write(&mut lb, format_args!("{}/{}", page + 1, PAGE_COUNT));
    let x = LCD_WIDTH.saturating_sub((lb.len as u16) * 8);
    lcd.show_string(x, 4, lb.as_str(), COLOR_WHITE, COLOR_HEADER_BG);
}

pub(crate) fn draw_header(lcd: &mut Lcd, page: u8, rtc: &RtcTimeProvider) {
    lcd.fill_rect(0, 0, LCD_WIDTH - 1, 23, COLOR_HEADER_BG);
    show_header_time(lcd, rtc);
    show_page_indicator(lcd, page, false);
}

/// 翻页时只刷新标题栏右侧页码区域, 避免整条标题栏/时间重绘
pub(crate) fn show_header_page(lcd: &mut Lcd, page: u8) {
    show_page_indicator(lcd, page, true);
}

/// 请求切换页面: 目标页与当前页相同时跳过整页重绘
pub(crate) fn request_page(page: &mut u8, page_changed: &mut bool, target: u8) {
    if *page == target {
        defmt::info!("page {} already active, skip redraw", target + 1);
        return;
    }
    *page = target;
    *page_changed = true;
}

pub(crate) fn draw_play_volume(lcd: &mut Lcd) {
    let vol = AUDIO_VOLUME.load(Ordering::Relaxed) as i16;
    let mut lb = LineBuf::new();
    let _ = core::fmt::write(&mut lb, format_args!("Vol: {:+}dB (VOL+/-)", vol - 30));
    lcd.fill_rect(8, 178, 232, 193, COLOR_BLACK);
    lcd.show_string(8, 178, lb.as_str(), COLOR_GREEN, COLOR_BLACK);
}

pub(crate) fn adjust_volume(i2c: &mut BitI2c, delta: i8) {
    let cur = AUDIO_VOLUME.load(Ordering::Relaxed) as i16;
    let next = (cur + delta as i16).clamp(0, 33) as u8;
    if next != cur as u8 {
        AUDIO_VOLUME.store(next, Ordering::Relaxed);
        let _ = es8388::set_volume(i2c, next);
        defmt::info!("VOL: step={} db={}", next as u32, next as i16 - 30);
    }
}

pub(crate) fn trigger_beep_ms(ms: u32) -> bool {
    if !BEEPING.swap(true, Ordering::Relaxed) {
        BEEP_DURATION_MS.store(ms, Ordering::Relaxed);
        BEEP_SIGNAL.signal(());
        true
    } else {
        false
    }
}

pub(crate) fn trigger_beep() -> bool {
    trigger_beep_ms(120)
}

pub(crate) fn led_mode_name(mode: u8) -> &'static str {
    match mode {
        1 => "RED",
        2 => "GREEN",
        3 => "BLUE",
        _ => "AUTO",
    }
}

pub(crate) fn apply_rgb(
    red: &mut Output<'static>,
    green: &mut Output<'static>,
    blue: &mut Output<'static>,
    on: bool,
    mode: u8,
) {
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
pub(crate) fn draw_footer(lcd: &mut Lcd, page: u8) {
    lcd.fill_rect(0, 206, LCD_WIDTH - 1, LCD_HEIGHT - 1, COLOR_BLACK);
    lcd.show_string(6, 206, "K2:< K0:>", COLOR_CYAN, COLOR_BLACK);
    let mut k1 = LineBuf::new();
    let mut wk = LineBuf::new();
    let mut k1_col = COLOR_YELLOW;
    let mut wk_col = COLOR_GREEN;
    match page {
        PAGE_IMU => {
            let on = IMU_TELEMETRY_ENABLED.load(Ordering::Relaxed);
            let _ = core::fmt::write(
                &mut k1,
                format_args!("K1:NET TELEM {}", if on { "ON" } else { "OFF" }),
            );
            k1_col = if on { COLOR_GREEN } else { COLOR_YELLOW };
            let _ = core::fmt::write(
                &mut wk,
                format_args!(
                    "WK_UP:UNITS {}",
                    if IMU_SCALED.load(Ordering::Relaxed) {
                        "SCALED"
                    } else {
                        "RAW"
                    }
                ),
            );
        }
        PAGE_SYS => {
            let on = LED_ENABLED.load(Ordering::Relaxed);
            let _ = core::fmt::write(
                &mut k1,
                format_args!("K1:LED {}", if on { "ON" } else { "OFF" }),
            );
            k1_col = if on { COLOR_GREEN } else { COLOR_YELLOW };
            let _ = core::fmt::write(
                &mut wk,
                format_args!(
                    "WK_UP:LED {}",
                    led_mode_name(LED_MODE.load(Ordering::Relaxed))
                ),
            );
        }
        PAGE_NET => {
            let st = WIFI_STATE.load(Ordering::Relaxed);
            if st == WIFI_ST_JOINED || st == WIFI_ST_TCP {
                let _ = core::fmt::write(&mut k1, format_args!("K1:NTP SYNC"));
                let _ = core::fmt::write(&mut wk, format_args!("WK_UP:SEND PING"));
            } else if st == WIFI_ST_JOINING {
                let _ = core::fmt::write(&mut k1, format_args!("K1:JOINING..."));
                let _ = core::fmt::write(&mut wk, format_args!("WK_UP:SEND PING"));
            } else {
                let _ = core::fmt::write(&mut k1, format_args!("K1:WIFI JOIN"));
                let _ = core::fmt::write(&mut wk, format_args!("WK_UP:SEND PING"));
            }
        }
        PAGE_DIAG => {
            let on = DAC_ENABLED.load(Ordering::Relaxed);
            let _ = core::fmt::write(
                &mut k1,
                format_args!("K1:DAC {}", if on { "ON" } else { "OFF" }),
            );
            k1_col = if on { COLOR_GREEN } else { COLOR_YELLOW };
            let _ = core::fmt::write(&mut wk, format_args!("WK_UP:DAC STEP+"));
        }
        PAGE_IR => {
            let _ = core::fmt::write(&mut k1, format_args!("K1:CLEAR STATS"));
            let hold = IR_HOLD.load(Ordering::Relaxed);
            let _ = core::fmt::write(
                &mut wk,
                format_args!("WK_UP:HOLD {}", if hold { "ON" } else { "OFF" }),
            );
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
        PAGE_PWM => {
            let _ = core::fmt::write(&mut k1, format_args!("K1:SWEEP ON/OFF"));
            let _ = core::fmt::write(&mut wk, format_args!("WK_UP:DUTY +100"));
        }
        PAGE_DMA => {
            let _ = core::fmt::write(&mut k1, format_args!("K1:DMA 64B"));
            let _ = core::fmt::write(&mut wk, format_args!("WK_UP:DMA 128B"));
        }
        PAGE_IRTX => {
            let _ = core::fmt::write(&mut k1, format_args!("K1:TX POWER"));
            let _ = core::fmt::write(&mut wk, format_args!("WK_UP:TX NEXT"));
        }
        PAGE_EEPROM => {
            let _ = core::fmt::write(&mut k1, format_args!("K1:WRITE TEST"));
            let _ = core::fmt::write(&mut wk, format_args!("WK_UP:READ"));
        }
        PAGE_DSP => {
            let _ = core::fmt::write(&mut k1, format_args!("K1:RUN DSP"));
            let _ = core::fmt::write(&mut wk, format_args!("WK_UP:PRESET"));
        }
        _ => {}
    }
    lcd.show_string(96, 206, k1.as_str(), k1_col, COLOR_BLACK);
    lcd.show_string(6, 222, wk.as_str(), wk_col, COLOR_BLACK);
}

pub(crate) fn show_led_row(lcd: &mut Lcd, y: u16, led_on: bool) {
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

pub(crate) fn show_tf_imu(lcd: &mut Lcd, sd_ok: bool) {
    if sd_ok {
        lcd.show_string(170, 28, "TF:OK", COLOR_GREEN, COLOR_BLACK);
    } else {
        lcd.show_string(170, 28, "TF:--", COLOR_RED, COLOR_BLACK);
    }
}

/// 页面 0: IMU 实时数据 (静态部分)
pub(crate) fn draw_imu_page_static(lcd: &mut Lcd, imu_ok: bool, sd_ok: bool) {
    if imu_ok {
        lcd.show_string(12, 28, "ICM20608 online", COLOR_GREEN, COLOR_BLACK);
    } else {
        lcd.show_string(12, 28, "ICM20608 error!", COLOR_RED, COLOR_BLACK);
    }
    show_tf_imu(lcd, sd_ok);
    const LABEL_X: u16 = 40;
    let labels: [&str; 7] = [
        "Accel X:", "Accel Y:", "Accel Z:", "Gyro  X:", "Gyro  Y:", "Gyro  Z:", "Temp   :",
    ];
    for (i, label) in labels.iter().enumerate() {
        lcd.show_string(LABEL_X, 52 + i as u16 * 22, label, COLOR_CYAN, COLOR_BLACK);
    }
}

/// 页面 1: 外设状态
pub(crate) fn draw_sys_page(lcd: &mut Lcd, info: &SysInfo, led_on: bool) {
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
        lcd.show_string(
            110,
            row_y(1),
            v.as_str(),
            if info.flash_rw_ok {
                COLOR_GREEN
            } else {
                COLOR_YELLOW
            },
            COLOR_BLACK,
        );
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
    lcd.show_string(12, row_y(6), "Net Telem:", COLOR_CYAN, COLOR_BLACK);
    if IMU_TELEMETRY_ENABLED.load(Ordering::Relaxed) {
        lcd.show_string(110, row_y(6), "ON TCP", COLOR_GREEN, COLOR_BLACK);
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

pub(crate) fn net_state_color(st: u8) -> u16 {
    match st {
        WIFI_ST_TCP | WIFI_ST_JOINED => COLOR_GREEN,
        WIFI_ST_READY | WIFI_ST_JOINING | WIFI_ST_NONE => COLOR_YELLOW,
        _ => COLOR_RED,
    }
}

pub(crate) fn show_fit(lcd: &mut Lcd, x: u16, y: u16, text: &str, max_chars: usize, color: u16) {
    let n = text.len().min(max_chars);
    lcd.show_string(x, y, &text[..n], color, COLOR_BLACK);
}

pub(crate) fn show_net_static_rows(lcd: &mut Lcd, cfg: &NodeConfig) {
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

pub(crate) fn show_net_state(lcd: &mut Lcd) {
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

pub(crate) fn show_net_target(lcd: &mut Lcd) {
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

pub(crate) fn show_net_local(lcd: &mut Lcd) {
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

pub(crate) fn show_net_mac(lcd: &mut Lcd) {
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

pub(crate) fn show_net_sent(lcd: &mut Lcd) {
    let mut c = LineBuf::new();
    let _ = core::fmt::write(
        &mut c,
        format_args!("{}", NET_TX_COUNT.load(Ordering::Relaxed)),
    );
    lcd.show_string(6, NET_ROW_Y[7], "TX   :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(64, NET_ROW_Y[7], c.as_str(), COLOR_YELLOW, COLOR_BLACK);
}

pub(crate) fn show_net_time(lcd: &mut Lcd) {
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

pub(crate) fn show_net_ntp(lcd: &mut Lcd, cfg: &NodeConfig) {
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
            let _ = core::fmt::write(
                &mut v,
                format_args!("{}{}", src, core::net::Ipv6Addr::from(a)),
            );
        } else {
            let _ = core::fmt::write(
                &mut v,
                format_args!("{}{}.{}.{}.{}", src, a[0], a[1], a[2], a[3]),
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
pub(crate) fn draw_net_page(lcd: &mut Lcd, cfg: &NodeConfig) {
    show_net_static_rows(lcd, cfg);
    update_net_dynamic(lcd, cfg);
}

/// 页面 3 动态刷新 (状态/地址/目标/MAC/发送计数/时间/NTP)
pub(crate) fn update_net_dynamic(lcd: &mut Lcd, cfg: &NodeConfig) {
    show_net_state(lcd);
    show_net_target(lcd);
    show_net_local(lcd);
    show_net_mac(lcd);
    show_net_sent(lcd);
    show_net_time(lcd);
    show_net_ntp(lcd, cfg);
}

const DIAG_ROW_Y: [u16; 10] = [26, 44, 62, 80, 98, 116, 134, 152, 170, 188];

pub(crate) fn draw_diag_page(lcd: &mut Lcd) {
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

pub(crate) fn update_diag_dynamic(lcd: &mut Lcd) {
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
            lcd.show_string(
                120,
                DIAG_ROW_Y[2 + i],
                b.as_str(),
                COLOR_YELLOW,
                COLOR_BLACK,
            );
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
    let _ = core::fmt::write(&mut b, format_args!("{:>4} {}mV", vr, vref_mv));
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
    let _ = core::fmt::write(
        &mut b,
        format_args!("{}", TIM4_TICKS.load(Ordering::Relaxed)),
    );
    lcd.show_string(120, DIAG_ROW_Y[8], b.as_str(), COLOR_GREEN, COLOR_BLACK);

    // RNG
    let mut b = LineBuf::new();
    let _ = core::fmt::write(
        &mut b,
        format_args!("{:08X}", RNG_LAST.load(Ordering::Relaxed)),
    );
    lcd.show_string(120, DIAG_ROW_Y[9], b.as_str(), COLOR_YELLOW, COLOR_BLACK);
}

pub(crate) const IR_ROW_Y: [u16; 8] = [34, 55, 76, 97, 118, 139, 160, 181];

pub(crate) fn draw_ir_page(lcd: &mut Lcd) {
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

pub(crate) fn update_ir_dynamic(lcd: &mut Lcd) {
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
    let _ = core::fmt::write(
        &mut b,
        format_args!("0x{:02X} ({})", st.nec_cmd, st.nec_cmd),
    );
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
pub(crate) fn draw_buzz_page(lcd: &mut Lcd) {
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
pub(crate) fn draw_zh_page(lcd: &mut Lcd) {
    let style = ZH_STYLE.load(Ordering::Relaxed);
    let sample = ZH_SAMPLE.load(Ordering::Relaxed) & 1;
    let c1 = if style == 0 {
        COLOR_YELLOW
    } else {
        COLOR_MAGENTA
    };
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
        lcd.show_string(
            8,
            ZH_ROW_Y[4],
            "STM32L475VE 开发板",
            COLOR_WHITE,
            COLOR_BLACK,
        );
        lcd.show_string(8, ZH_ROW_Y[5], "你好，世界！", COLOR_MAGENTA, COLOR_BLACK);
        lcd.show_string(
            8,
            ZH_ROW_Y[6],
            "汉字显示测试 16x16",
            COLOR_CYAN,
            COLOR_BLACK,
        );
    } else {
        lcd.show_string(8, ZH_ROW_Y[3], "嵌入式系统开发", COLOR_GREEN, COLOR_BLACK);
        lcd.show_string(8, ZH_ROW_Y[4], "潘多拉物联网节点", COLOR_WHITE, COLOR_BLACK);
        lcd.show_string(8, ZH_ROW_Y[5], "中文点阵字库", COLOR_MAGENTA, COLOR_BLACK);
        lcd.show_string(8, ZH_ROW_Y[6], "UTF-8 编码测试", COLOR_CYAN, COLOR_BLACK);
    }
    lcd.show_string(
        8,
        ZH_ROW_Y[7],
        if style == 0 {
            "Style: Default"
        } else {
            "Style: Highlight"
        },
        COLOR_YELLOW,
        COLOR_BLACK,
    );
}

/// 页面 8: 图片显示实验占位画面 (实际 BMP/JPEG 由主循环异步从 TF 卡读取并满屏绘制)
pub(crate) fn draw_img_page_wait(lcd: &mut Lcd) {
    let idx = IMG_INDEX.load(Ordering::Relaxed) as usize % IMG_PATHS.len();
    lcd.show_string(8, 44, "Image Display Demo", COLOR_YELLOW, COLOR_BLACK);
    lcd.show_string(8, 74, "Reading TF picture...", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 104, IMG_PATHS[idx], COLOR_WHITE, COLOR_BLACK);
    lcd.show_string(8, 134, "240x240 BMP/JPEG", COLOR_YELLOW, COLOR_BLACK);
    lcd.show_string(8, 164, "K1:Next  WK_UP:Prev", COLOR_GREEN, COLOR_BLACK);
}

pub(crate) fn audio_time_str(frames: u32) -> LineBuf {
    let secs = frames / 44_100;
    let mut lb = LineBuf::new();
    let _ = core::fmt::write(&mut lb, format_args!("{:02}:{:02}", secs / 60, secs % 60));
    lb
}

pub(crate) fn draw_play_dynamic(lcd: &mut Lcd) {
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
            format_args!(
                "{} {}/{}",
                audio::TRACK_NAMES[track],
                track + 1,
                track_total.max(1)
            ),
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

pub(crate) fn draw_play_page(lcd: &mut Lcd) {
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

pub(crate) fn draw_rec_dynamic(lcd: &mut Lcd) {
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
        let _ = core::fmt::write(
            &mut eb,
            format_args!("{} (code {})", st_txt, audio::last_error()),
        );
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

pub(crate) fn draw_rec_page(lcd: &mut Lcd) {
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

fn show_dyn(lcd: &mut Lcd, y: u16, text: &str, color: u16) {
    lcd.fill_rect(88, y, 236, y + 15, COLOR_BLACK);
    lcd.show_string(88, y, text, color, COLOR_BLACK);
}

pub(crate) fn draw_pwm_page(lcd: &mut Lcd) {
    lcd.show_string(8, 28, "PWM Output (Exp 9)", COLOR_YELLOW, COLOR_BLACK);
    lcd.show_string(8, 52, "Timer :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(88, 52, "TIM5 CH1/CH2 1kHz", COLOR_WHITE, COLOR_BLACK);
    lcd.show_string(8, 74, "Pins  :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(88, 74, "PA0(CH1) PA1(CH2)", COLOR_WHITE, COLOR_BLACK);
    lcd.show_string(8, 96, "State :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 118, "Mode  :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 140, "Duty1 :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 162, "Duty2 :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 184, "Motor :", COLOR_CYAN, COLOR_BLACK);
    update_pwm_dynamic(lcd);
}

pub(crate) fn update_pwm_dynamic(lcd: &mut Lcd) {
    let en = pwm::enabled();
    let sw = pwm::sweeping();
    show_dyn(
        lcd,
        96,
        if en { "RUN" } else { "STOP" },
        if en { COLOR_GREEN } else { COLOR_YELLOW },
    );
    let mode = if sw {
        "AUTO SWEEP"
    } else if en {
        "MANUAL DUTY"
    } else {
        "OFF"
    };
    show_dyn(lcd, 118, mode, if sw { COLOR_GREEN } else { COLOR_YELLOW });
    let mut lb = LineBuf::new();
    let _ = core::fmt::write(&mut lb, format_args!("{:>4}/1000", pwm::ch1()));
    show_dyn(lcd, 140, lb.as_str(), COLOR_WHITE);
    let mut lb = LineBuf::new();
    let _ = core::fmt::write(&mut lb, format_args!("{:>4}/1000", pwm::ch2()));
    show_dyn(lcd, 162, lb.as_str(), COLOR_WHITE);
    let (mtxt, mcol) = if !en {
        ("STOPPED", COLOR_YELLOW)
    } else if sw {
        if pwm::ch1() > 0 {
            ("SWEEP FWD", COLOR_GREEN)
        } else {
            ("SWEEP REV", COLOR_GREEN)
        }
    } else if pwm::ch1() > 0 {
        ("FWD", COLOR_GREEN)
    } else if pwm::ch2() > 0 {
        ("REV", COLOR_GREEN)
    } else {
        ("IDLE", COLOR_YELLOW)
    };
    show_dyn(lcd, 184, mtxt, mcol);
}

pub(crate) fn draw_dma_page(lcd: &mut Lcd) {
    lcd.show_string(8, 28, "DMA UART TX (Exp 17)", COLOR_YELLOW, COLOR_BLACK);
    lcd.show_string(8, 52, "Channel:", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(88, 52, "DMA1_CH4 (C4S=2)", COLOR_WHITE, COLOR_BLACK);
    lcd.show_string(8, 74, "Mode   :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(88, 74, "MEM -> USART1 TX", COLOR_WHITE, COLOR_BLACK);
    lcd.show_string(8, 96, "Width  :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(88, 96, "8-bit mem++", COLOR_WHITE, COLOR_BLACK);
    lcd.show_string(8, 118, "Last   :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 140, "Time   :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 162, "Result :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 184, "Output :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(88, 184, "UART1 115200 8N1", COLOR_WHITE, COLOR_BLACK);
    update_dma_dynamic(lcd);
}

pub(crate) fn update_dma_dynamic(lcd: &mut Lcd) {
    let bytes = dma_test::last_bytes();
    if bytes == 0 {
        show_dyn(lcd, 118, "no test yet", COLOR_YELLOW);
        show_dyn(lcd, 140, "--", COLOR_YELLOW);
        show_dyn(lcd, 162, "--", COLOR_YELLOW);
    } else {
        let mut lb = LineBuf::new();
        let _ = core::fmt::write(&mut lb, format_args!("{} bytes", bytes));
        show_dyn(lcd, 118, lb.as_str(), COLOR_WHITE);
        let mut lb = LineBuf::new();
        let _ = core::fmt::write(&mut lb, format_args!("{} us", dma_test::last_us()));
        show_dyn(lcd, 140, lb.as_str(), COLOR_WHITE);
        let ok = dma_test::last_ok();
        show_dyn(
            lcd,
            162,
            if ok { "PASS" } else { "FAIL" },
            if ok { COLOR_GREEN } else { COLOR_RED },
        );
    }
}

pub(crate) fn draw_irtx_page(lcd: &mut Lcd) {
    lcd.show_string(8, 28, "IR Transmit (Exp 22)", COLOR_YELLOW, COLOR_BLACK);
    lcd.show_string(8, 52, "TX Pin :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(88, 52, "PB0 38kHz NEC", COLOR_WHITE, COLOR_BLACK);
    lcd.show_string(8, 74, "Last TX:", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 96, "TX Cnt :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 118, "RX Seen:", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 140, "RX Key :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 162, "RX Cmd :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 184, "RX Addr:", COLOR_CYAN, COLOR_BLACK);
    update_irtx_dynamic(lcd);
}

pub(crate) fn update_irtx_dynamic(lcd: &mut Lcd) {
    let last = ir_tx::last_key();
    let cnt = ir_tx::count();
    if cnt == 0 {
        show_dyn(lcd, 74, "--", COLOR_YELLOW);
    } else {
        let mut lb = LineBuf::new();
        let _ = core::fmt::write(&mut lb, format_args!("{} {}", last, ir::symbol_for(last)));
        show_dyn(lcd, 74, lb.as_str(), COLOR_GREEN);
    }
    let mut lb = LineBuf::new();
    let _ = core::fmt::write(&mut lb, format_args!("{}", cnt));
    show_dyn(lcd, 96, lb.as_str(), COLOR_WHITE);

    let st = ir::status();
    if st.seen {
        show_dyn(lcd, 118, "YES", COLOR_GREEN);
        let mut lb = LineBuf::new();
        let _ = core::fmt::write(&mut lb, format_args!("{} {}", st.key, st.symbol));
        show_dyn(lcd, 140, lb.as_str(), COLOR_GREEN);
        let mut lb = LineBuf::new();
        let _ = core::fmt::write(
            &mut lb,
            format_args!("0x{:02X} rep={}", st.nec_cmd, st.repeat),
        );
        show_dyn(lcd, 162, lb.as_str(), COLOR_YELLOW);
        let mut lb = LineBuf::new();
        let _ = core::fmt::write(&mut lb, format_args!("0x{:02X}", st.addr));
        show_dyn(lcd, 184, lb.as_str(), COLOR_WHITE);
    } else {
        show_dyn(lcd, 118, "NO", COLOR_YELLOW);
        show_dyn(lcd, 140, "--", COLOR_YELLOW);
        show_dyn(lcd, 162, "--", COLOR_YELLOW);
        show_dyn(lcd, 184, "--", COLOR_YELLOW);
    }
}

pub(crate) fn draw_eeprom_page(lcd: &mut Lcd) {
    lcd.show_string(8, 28, "Flash EEPROM (Exp 24)", COLOR_YELLOW, COLOR_BLACK);
    lcd.show_string(8, 52, "Addr  :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(88, 52, "0x0807F800 (2KB)", COLOR_WHITE, COLOR_BLACK);
    lcd.show_string(8, 74, "State :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 96, "Length:", COLOR_CYAN, COLOR_BLACK);
    update_eeprom_dynamic(lcd);
}

pub(crate) fn update_eeprom_dynamic(lcd: &mut Lcd) {
    if eeprom::valid() {
        show_dyn(lcd, 74, "VALID", COLOR_GREEN);
        let mut lb = LineBuf::new();
        let _ = core::fmt::write(&mut lb, format_args!("{} bytes", eeprom::len()));
        show_dyn(lcd, 96, lb.as_str(), COLOR_WHITE);
    } else {
        show_dyn(lcd, 74, "EMPTY", COLOR_YELLOW);
        show_dyn(lcd, 96, "0 bytes", COLOR_WHITE);
    }
    // 数据区 4 行 x 28 ASCII 字符 (y118/139/160/181)
    lcd.fill_rect(8, 114, 232, 204, COLOR_BLACK);
    let txt = eeprom::cached_text();
    let bytes = txt.as_bytes();
    let mut row = 0usize;
    let mut pos = 0usize;
    while pos < bytes.len() && row < 4 {
        let end = (pos + 28).min(bytes.len());
        let chunk = &bytes[pos..end];
        if let Ok(s) = core::str::from_utf8(chunk) {
            lcd.show_string(8, 118 + row as u16 * 21, s, COLOR_WHITE, COLOR_BLACK);
        }
        pos = end;
        row += 1;
    }
}

pub(crate) fn draw_dsp_page(lcd: &mut Lcd) {
    lcd.show_string(8, 28, "DSP FFT/FIR (Exp 33)", COLOR_YELLOW, COLOR_BLACK);
    lcd.show_string(8, 52, "Preset :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 74, "FFT    :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(88, 74, "128 pt @ 8kHz", COLOR_WHITE, COLOR_BLACK);
    lcd.show_string(8, 96, "Time   :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 118, "Peak1  :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 140, "Peak2  :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 162, "Peak3  :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(8, 184, "FIR    :", COLOR_CYAN, COLOR_BLACK);
    update_dsp_dynamic(lcd);
}

pub(crate) fn update_dsp_dynamic(lcd: &mut Lcd) {
    let preset = dsp::preset();
    let ptxt = match preset {
        0 => "multi 3/12/24",
        1 => "multi 5/10/40",
        _ => "tone 32 + 8",
    };
    show_dyn(lcd, 52, ptxt, COLOR_GREEN);
    let mut lb = LineBuf::new();
    let _ = core::fmt::write(&mut lb, format_args!("{} us", dsp::last_us()));
    show_dyn(lcd, 96, lb.as_str(), COLOR_WHITE);
    let mut lb = LineBuf::new();
    let _ = core::fmt::write(
        &mut lb,
        format_args!(
            "b{} {}Hz {}",
            dsp::peak_bin(),
            dsp::peak_hz(),
            dsp::peak_mag()
        ),
    );
    show_dyn(lcd, 118, lb.as_str(), COLOR_YELLOW);
    let mut lb = LineBuf::new();
    let _ = core::fmt::write(
        &mut lb,
        format_args!(
            "b{} {}Hz {}",
            dsp::peak2_bin(),
            dsp::peak2_hz(),
            dsp::peak2_mag()
        ),
    );
    show_dyn(lcd, 140, lb.as_str(), COLOR_YELLOW);
    let mut lb = LineBuf::new();
    let _ = core::fmt::write(
        &mut lb,
        format_args!(
            "b{} {}Hz {}",
            dsp::peak3_bin(),
            dsp::peak3_hz(),
            dsp::peak3_mag()
        ),
    );
    show_dyn(lcd, 162, lb.as_str(), COLOR_YELLOW);
    let mut lb = LineBuf::new();
    let _ = core::fmt::write(
        &mut lb,
        format_args!(
            "dc={} alt={} ok={}",
            dsp::fir_dc(),
            dsp::fir_alt(),
            if dsp::fir_ok() { 1 } else { 0 }
        ),
    );
    show_dyn(
        lcd,
        184,
        lb.as_str(),
        if dsp::fir_ok() {
            COLOR_GREEN
        } else {
            COLOR_RED
        },
    );
}

pub(crate) fn draw_page(lcd: &mut Lcd, page: u8, info: &SysInfo, cfg: &NodeConfig, led_on: bool) {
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
        PAGE_PWM => draw_pwm_page(lcd),
        PAGE_DMA => draw_dma_page(lcd),
        PAGE_IRTX => draw_irtx_page(lcd),
        PAGE_EEPROM => draw_eeprom_page(lcd),
        PAGE_DSP => draw_dsp_page(lcd),
        _ => {}
    }
}

pub(crate) fn refresh_sd_ui(
    lcd: &mut Lcd,
    page: u8,
    info: &SysInfo,
    cfg: &NodeConfig,
    led_on: bool,
) {
    match page {
        PAGE_IMU => show_tf_imu(lcd, info.sd_ok),
        PAGE_SYS => draw_page(lcd, PAGE_SYS, info, cfg, led_on),
        PAGE_NET => draw_page(lcd, PAGE_NET, info, cfg, led_on),
        _ => {}
    }
}

pub(crate) async fn show_image_page(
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
