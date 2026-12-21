#![allow(dead_code)]

//! 全局共享状态与页面常量。
//! 主循环、页面绘制、待机电源管理和命令行模块通过这里的原子量/静态量交换信息。

use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;

use crate::sd_card::SdCard;

pub type SdMutex = Mutex<CriticalSectionRawMutex, SdCard>;

pub const PAGE_COUNT: u8 = 15;
pub const PAGE_IMU: u8 = 0;
pub const PAGE_SYS: u8 = 1;
pub const PAGE_NET: u8 = 2;
pub const PAGE_DIAG: u8 = 3;
pub const PAGE_IR: u8 = 4;
pub const PAGE_BUZZ: u8 = 5;
pub const PAGE_ZH: u8 = 6;
pub const PAGE_IMG: u8 = 7;
pub const PAGE_PLAY: u8 = 8;
pub const PAGE_REC: u8 = 9;
pub const PAGE_PWM: u8 = 10;
pub const PAGE_DMA: u8 = 11;
pub const PAGE_IRTX: u8 = 12;
pub const PAGE_EEPROM: u8 = 13;
pub const PAGE_DSP: u8 = 14;

pub static ZH_STYLE: AtomicU8 = AtomicU8::new(0);
pub static ZH_SAMPLE: AtomicU8 = AtomicU8::new(0);
pub static IMG_INDEX: AtomicU8 = AtomicU8::new(0);
/// IMU 显示单位: false=原始 ADC 值, true=mg/dps 物理量
pub static IMU_SCALED: AtomicBool = AtomicBool::new(false);
/// RGB 模式: 0=自动 1Hz 轮换, 1=常亮红, 2=常亮绿, 3=常亮蓝
pub static LED_MODE: AtomicU8 = AtomicU8::new(0);
/// 红外页 WK_UP 冻结/继续动态刷新
pub static IR_HOLD: AtomicBool = AtomicBool::new(false);
/// ES8388 耳机输出音量 0..33 (0=-30dB, 30=0dB, 33=+3dB)，默认 24 = -6dB
pub static AUDIO_VOLUME: AtomicU8 = AtomicU8::new(24);
pub const IMG_PATHS: [&str; 3] = [
    "PICTURE/PANDORA.BMP",
    "PICTURE/PANDORA.JPG",
    "PICTURE/COLOR_BARS.BMP",
];

/// RGB 指示灯开关 (SYS 页 KEY1 / 遥控 POWER 控制)
pub static LED_ENABLED: AtomicBool = AtomicBool::new(true);
/// 按键 EXTI 事件位: bit0 KEY0, bit1 KEY1, bit2 KEY2
pub static KEY_EVENTS: AtomicU8 = AtomicU8::new(0);
pub static WWDG_ACTIVE: AtomicBool = AtomicBool::new(false);
pub static AHT_VALID: AtomicBool = AtomicBool::new(false);
pub static AHT_TEMP_TENTHS: AtomicI32 = AtomicI32::new(0);
pub static AHT_HUM_TENTHS: AtomicU32 = AtomicU32::new(0);
pub static AP_VALID: AtomicBool = AtomicBool::new(false);
pub static AP_IR: AtomicU32 = AtomicU32::new(0);
pub static AP_PS: AtomicU32 = AtomicU32::new(0);
pub static AP_ALS: AtomicU32 = AtomicU32::new(0);
pub static RNG_LAST: AtomicU32 = AtomicU32::new(0);
/// IMU 页 KEY1: 网络遥测输出开关 (UART1 仅用于调试命令行)
pub static IMU_TELEMETRY_ENABLED: AtomicBool = AtomicBool::new(true);
/// 诊断页 KEY1: DAC 阶梯输出开关
pub static DAC_ENABLED: AtomicBool = AtomicBool::new(true);
pub static ADC_VREF_RAW: AtomicU32 = AtomicU32::new(0);
pub static ADC_TEMP_RAW: AtomicU32 = AtomicU32::new(0);
pub static ADC_TEMP_TENTHS: AtomicI32 = AtomicI32::new(0);
pub static DAC_LAST: AtomicU32 = AtomicU32::new(0);
pub static TIM4_TICKS: AtomicU32 = AtomicU32::new(0);
pub static BEEPING: AtomicBool = AtomicBool::new(false);
pub static BEEP_DURATION_MS: AtomicU32 = AtomicU32::new(120);
pub static BEEP_SIGNAL: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// 显示时区偏移 (小时), RTC 内部保存 UTC, 显示时换算为本地时间
pub static TZ_OFFSET_HOURS: AtomicI32 = AtomicI32::new(8);
/// 最近一次 RTC 校时来源: 0=仅 RTC, 2=TCP $TIME, 3=NTP
pub static TIME_SYNC_SRC: AtomicU8 = AtomicU8::new(0);
/// 启动/联网等待期间由 TIM4 中断驱动 RGB 指示, 进入主循环后关闭
pub static BOOT_LED_ACTIVE: AtomicBool = AtomicBool::new(true);
pub static BOOT_LED_STEP: AtomicU8 = AtomicU8::new(0);
pub static TIM4_SUBTICKS: AtomicU8 = AtomicU8::new(0);
pub static BOOT_RESET_FLAGS: AtomicU32 = AtomicU32::new(0);
pub static IR_WAKE_PENDING: AtomicBool = AtomicBool::new(false);
pub static WKUP_COUNT: AtomicU32 = AtomicU32::new(0);
/// IRTX 页面 WK_UP 测试键值索引
pub static IR_TX_TEST_IDX: AtomicU8 = AtomicU8::new(0);
/// EEPROM 页面 KEY1 测试文本序号
pub static EE_TEST_SEQ: AtomicU8 = AtomicU8::new(0);

// AP6181 WiFi 状态 (网络页显示)
pub const WIFI_ST_NONE: u8 = 0;
pub const WIFI_ST_INIT_FAIL: u8 = 1;
pub const WIFI_ST_READY: u8 = 2;
pub const WIFI_ST_JOINING: u8 = 3;
pub const WIFI_ST_JOINED: u8 = 4;
pub const WIFI_ST_TCP: u8 = 5;
pub static WIFI_STATE: AtomicU8 = AtomicU8::new(WIFI_ST_NONE);
pub static WIFI_LAST_ERR: AtomicI32 = AtomicI32::new(0);
pub static WIFI_MAC: [AtomicU8; 6] = [
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
];
pub static WIFI_MAC_VALID: AtomicBool = AtomicBool::new(false);
/// NET 页/命令行请求执行 WiFi 扫描并连接 (避免启动阶段等待联网)
pub static WIFI_JOIN_REQ: AtomicBool = AtomicBool::new(false);
pub static NET_TX_COUNT: AtomicU32 = AtomicU32::new(0);
pub static NET_NTP_STATE: AtomicU8 = AtomicU8::new(0);
pub static NET_NTP_SOURCE: AtomicU8 = AtomicU8::new(0);
pub static NET_NTP_VALID: AtomicBool = AtomicBool::new(false);
pub static NET_NTP_IS_V6: AtomicBool = AtomicBool::new(false);
pub static NET_NTP_ADDR: [AtomicU8; 16] = [
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
];
pub static NET_IP_VALID: AtomicBool = AtomicBool::new(false);
pub static NET_LOCAL_IP: [AtomicU8; 4] = [
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
];
pub static NET_TARGET_VALID: AtomicBool = AtomicBool::new(false);
pub static NET_TARGET_IS_V6: AtomicBool = AtomicBool::new(false);
pub static NET_TARGET_ADDR: [AtomicU8; 16] = [
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
];
pub static NET_LOCAL_V6_VALID: AtomicBool = AtomicBool::new(false);
pub static NET_LOCAL_V6: [AtomicU8; 16] = [
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
];

/// 固定大小栈缓冲, 用于格式化一行文本
pub struct LineBuf {
    pub buf: [u8; 128],
    pub len: usize,
}

impl LineBuf {
    pub fn new() -> Self {
        Self {
            buf: [0; 128],
            len: 0,
        }
    }
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
    pub fn as_bytes(&self) -> &[u8] {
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

/// 外设检测结果 (系统信息页显示)
pub struct SysInfo {
    pub imu_ok: bool,
    pub flash_ok: bool,
    pub flash_id: [u8; 3],
    pub flash_rw_ok: bool,
    pub sd_ok: bool,
    pub sd_type: u8,
    pub sd_sectors: u32,
    pub cfg_ok: bool,
    pub fw_status: u8,
}

pub const FW_UNKNOWN: u8 = 0;
pub const FW_NO_FILE: u8 = 1;
pub const FW_UP_TO_DATE: u8 = 2;
pub const FW_FLASHED: u8 = 3;
pub const FW_BAD: u8 = 4;
pub const FW_ERROR: u8 = 5;
