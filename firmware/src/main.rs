#![no_std]
#![no_main]

use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU8, Ordering};

use embassy_executor::Spawner;
use embassy_stm32::gpio::{Input, Level, Output, Pull, Speed};
use embassy_stm32::rcc::{
    Config as RccConfig, Hse, HseMode, Pll, PllMul, PllPreDiv, PllQDiv, PllRDiv, PllSource, Sysclk,
};
use embassy_stm32::sdmmc::{Config as SdmmcConfig, Sdmmc};
use embassy_stm32::spi::{Config as SpiConfig, Spi};
use embassy_stm32::time::Hertz;
use embassy_stm32::usart::{Config as UartConfig, UartTx};
use embassy_time::{Duration, Timer};

mod config;
mod fat32;
mod font;
mod i2c_bitbang;
mod icm20608;
mod lcd;
mod net;
mod sd_card;
mod w25q128;
mod wiced;

use static_cell::StaticCell;

// AP6181 的 SDMMC1 驱动需要 'static 生命周期以便 WICED 同步回调中使用
static SDMMC_CELL: StaticCell<Sdmmc<'static>> = StaticCell::new();

// AP6181 SDIO: SDMMC1 + DMA2_CH4
embassy_stm32::bind_interrupts!(struct ApSdIrqs {
    SDMMC1 => embassy_stm32::sdmmc::InterruptHandler<embassy_stm32::peripherals::SDMMC1>;
    DMA2_CHANNEL4 => embassy_stm32::dma::InterruptHandler<embassy_stm32::peripherals::DMA2_CH4>;
});

use config::NodeConfig;
use fat32::Fat32;
use i2c_bitbang::BitI2c;
use icm20608::Icm20608;
use lcd::{
    Lcd, COLOR_BLACK, COLOR_BLUE, COLOR_CYAN, COLOR_GREEN, COLOR_RED, COLOR_WHITE, COLOR_YELLOW,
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

const PAGE_COUNT: u8 = 3;
const PAGE_IMU: u8 = 0;
const PAGE_SYS: u8 = 1;
const PAGE_NET: u8 = 2;

/// RGB 走马灯开关 (KEY1 控制)
static LED_ENABLED: AtomicBool = AtomicBool::new(true);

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

/// 标题栏: 左侧名称, 右侧页码
fn draw_header(lcd: &mut Lcd, page: u8) {
    lcd.fill_rect(0, 0, LCD_WIDTH - 1, 23, COLOR_BLUE);
    lcd.show_string(8, 4, "Pandora IoT Node", COLOR_WHITE, COLOR_BLUE);
    let mut lb = LineBuf::new();
    let _ = core::fmt::write(&mut lb, format_args!("{}/{}", page + 1, PAGE_COUNT));
    lcd.show_string(204, 4, lb.as_str(), COLOR_WHITE, COLOR_BLUE);
}

/// 页脚: 按键提示 + RGB 灯状态
fn draw_footer(lcd: &mut Lcd, led_on: bool) {
    lcd.fill_rect(0, 210, LCD_WIDTH - 1, LCD_HEIGHT - 1, COLOR_BLACK);
    lcd.show_string(8, 216, "K2:< K0:> K1:LED", COLOR_CYAN, COLOR_BLACK);
    if led_on {
        lcd.show_string(160, 216, "LED:ON ", COLOR_GREEN, COLOR_BLACK);
    } else {
        lcd.show_string(160, 216, "LED:OFF", COLOR_RED, COLOR_BLACK);
    }
}

fn show_led_row(lcd: &mut Lcd, y: u16, led_on: bool) {
    lcd.show_string(12, y, "RGB LED :", COLOR_CYAN, COLOR_BLACK);
    if led_on {
        lcd.show_string(120, y, "ON ", COLOR_GREEN, COLOR_BLACK);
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

    // W25Q128 JEDEC ID
    lcd.show_string(12, row_y(1), "W25Q128 :", COLOR_CYAN, COLOR_BLACK);
    if info.flash_ok {
        let mut v = LineBuf::new();
        let _ = core::fmt::write(
            &mut v,
            format_args!(
                "{:02X} {:02X} {:02X}",
                info.flash_id[0], info.flash_id[1], info.flash_id[2]
            ),
        );
        lcd.show_string(120, row_y(1), v.as_str(), COLOR_GREEN, COLOR_BLACK);
    } else {
        lcd.show_string(120, row_y(1), "not found", COLOR_RED, COLOR_BLACK);
    }

    // Flash 读写测试
    lcd.show_string(12, row_y(2), "Flash RW:", COLOR_CYAN, COLOR_BLACK);
    if info.flash_rw_ok {
        lcd.show_string(120, row_y(2), "OK", COLOR_GREEN, COLOR_BLACK);
    } else {
        lcd.show_string(120, row_y(2), "FAIL", COLOR_RED, COLOR_BLACK);
    }

    // TF 卡 (实时检测)
    lcd.show_string(12, row_y(3), "TF Card :", COLOR_CYAN, COLOR_BLACK);
    if info.sd_ok {
        let mut v = LineBuf::new();
        let kind = if info.sd_type == 0x06 { "SDHC" } else { "SD" };
        let mb = (info.sd_sectors as u64 * 512) / (1024 * 1024);
        let _ = core::fmt::write(&mut v, format_args!("{} {}MB", kind, mb));
        lcd.show_string(120, row_y(3), v.as_str(), COLOR_GREEN, COLOR_BLACK);
    } else {
        lcd.show_string(120, row_y(3), "not inserted", COLOR_RED, COLOR_BLACK);
    }

    // TF 卡 pandora.cfg
    lcd.show_string(12, row_y(4), "TF Config:", COLOR_CYAN, COLOR_BLACK);
    if info.cfg_ok {
        lcd.show_string(120, row_y(4), "OK", COLOR_GREEN, COLOR_BLACK);
    } else if info.sd_ok {
        lcd.show_string(120, row_y(4), "missing/bad", COLOR_YELLOW, COLOR_BLACK);
    } else {
        lcd.show_string(120, row_y(4), "--", COLOR_RED, COLOR_BLACK);
    }

    // TF 卡 WiFi 固件
    lcd.show_string(12, row_y(5), "TF WiFi FW:", COLOR_CYAN, COLOR_BLACK);
    let (fw_txt, fw_col) = match info.fw_status {
        FW_UP_TO_DATE => ("up-to-date", COLOR_GREEN),
        FW_FLASHED => ("flashed OK", COLOR_GREEN),
        FW_NO_FILE => ("no file", COLOR_YELLOW),
        FW_BAD => ("bad RBL", COLOR_RED),
        FW_ERROR => ("error", COLOR_RED),
        _ if info.sd_ok => ("need FAT32", COLOR_YELLOW),
        _ => ("--", COLOR_RED),
    };
    lcd.show_string(120, row_y(5), fw_txt, fw_col, COLOR_BLACK);

    // RGB LED (动态)
    show_led_row(lcd, row_y(6), led_on);

    // USART1 遥测
    lcd.show_string(12, row_y(7), "USART1  :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(120, row_y(7), "115200 8N1", COLOR_YELLOW, COLOR_BLACK);
}

const NET_ROW_Y: [u16; 10] = [26, 44, 62, 80, 98, 116, 134, 152, 170, 188];

fn net_state_color(st: u8) -> u16 {
    match st {
        WIFI_ST_TCP | WIFI_ST_JOINED => COLOR_GREEN,
        WIFI_ST_READY | WIFI_ST_JOINING | WIFI_ST_NONE => COLOR_YELLOW,
        _ => COLOR_RED,
    }
}

fn show_net_static_rows(lcd: &mut Lcd, cfg: &NodeConfig) {
    lcd.show_string(8, NET_ROW_Y[0], "WiFi :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(72, NET_ROW_Y[0], "AP6181 WICED", COLOR_GREEN, COLOR_BLACK);

    let mut ssid = LineBuf::new();
    if cfg.valid() {
        let _ = core::fmt::write(&mut ssid, format_args!("{:.21}", cfg.ssid_str()));
    } else {
        let _ = core::fmt::write(&mut ssid, format_args!("--"));
    }
    lcd.show_string(8, NET_ROW_Y[2], "SSID :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(72, NET_ROW_Y[2], ssid.as_str(), COLOR_YELLOW, COLOR_BLACK);

    let mut host = LineBuf::new();
    if cfg.valid() {
        let _ = core::fmt::write(&mut host, format_args!("{:.21}", cfg.server_host_str()));
    } else {
        let _ = core::fmt::write(&mut host, format_args!("--"));
    }
    lcd.show_string(8, NET_ROW_Y[3], "Host :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(72, NET_ROW_Y[3], host.as_str(), COLOR_YELLOW, COLOR_BLACK);

    let mut port = LineBuf::new();
    let _ = core::fmt::write(&mut port, format_args!("{}", cfg.server_port));
    lcd.show_string(8, NET_ROW_Y[4], "Port :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(72, NET_ROW_Y[4], port.as_str(), COLOR_YELLOW, COLOR_BLACK);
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
        let _ = core::fmt::write(&mut v, format_args!("{:<21}", txt));
    }
    lcd.show_string(8, NET_ROW_Y[1], "State:", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(72, NET_ROW_Y[1], v.as_str(), net_state_color(st), COLOR_BLACK);
}

fn show_net_target(lcd: &mut Lcd) {
    let valid = NET_TARGET_VALID.load(Ordering::Relaxed);
    let is_v6 = NET_TARGET_IS_V6.load(Ordering::Relaxed);
    let mut v = LineBuf::new();
    if valid {
        if is_v6 {
            let mut a = [0u8; 16];
            for i in 0..16 {
                a[i] = NET_TARGET_ADDR[i].load(Ordering::Relaxed);
            }
            let _ = core::fmt::write(&mut v, format_args!("{}", core::net::Ipv6Addr::from(a)));
        } else {
            let a = [
                NET_TARGET_ADDR[0].load(Ordering::Relaxed),
                NET_TARGET_ADDR[1].load(Ordering::Relaxed),
                NET_TARGET_ADDR[2].load(Ordering::Relaxed),
                NET_TARGET_ADDR[3].load(Ordering::Relaxed),
            ];
            let _ = core::fmt::write(&mut v, format_args!("{}", core::net::Ipv4Addr::from(a)));
        }
    } else {
        let _ = core::fmt::write(&mut v, format_args!("resolving..."));
    }
    lcd.show_string(8, NET_ROW_Y[5], "Target:", COLOR_CYAN, COLOR_BLACK);
    let col = if valid {
        if is_v6 { COLOR_GREEN } else { COLOR_YELLOW }
    } else {
        COLOR_YELLOW
    };
    lcd.show_string(72, NET_ROW_Y[5], v.as_str(), col, COLOR_BLACK);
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
    lcd.show_string(8, NET_ROW_Y[6], "IPv4 :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(72, NET_ROW_Y[6], v4.as_str(), COLOR_YELLOW, COLOR_BLACK);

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
    lcd.show_string(8, NET_ROW_Y[7], "IPv6 :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(72, NET_ROW_Y[7], v6.as_str(), COLOR_YELLOW, COLOR_BLACK);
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
    lcd.show_string(8, NET_ROW_Y[8], "MAC  :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(72, NET_ROW_Y[8], v.as_str(), COLOR_YELLOW, COLOR_BLACK);
}

fn show_net_sent(lcd: &mut Lcd) {
    let mut c = LineBuf::new();
    let _ = core::fmt::write(
        &mut c,
        format_args!("{:>8}", NET_TX_COUNT.load(Ordering::Relaxed)),
    );
    lcd.show_string(8, NET_ROW_Y[9], "TX   :", COLOR_CYAN, COLOR_BLACK);
    lcd.show_string(72, NET_ROW_Y[9], c.as_str(), COLOR_YELLOW, COLOR_BLACK);
}

/// 页面 2: 网络状态 (AP6181 / WICED / IPv4+IPv6 / DNS)
fn draw_net_page(lcd: &mut Lcd, cfg: &NodeConfig) {
    show_net_static_rows(lcd, cfg);
    show_net_state(lcd);
    show_net_target(lcd);
    show_net_local(lcd);
    show_net_mac(lcd);
    show_net_sent(lcd);
}

/// 页面 2 动态刷新 (状态/目标/地址/MAC/发送计数)
fn update_net_dynamic(lcd: &mut Lcd) {
    show_net_state(lcd);
    show_net_target(lcd);
    show_net_local(lcd);
    show_net_mac(lcd);
    show_net_sent(lcd);
}

fn draw_page(lcd: &mut Lcd, page: u8, info: &SysInfo, cfg: &NodeConfig, led_on: bool) {
    // 清除内容区 (标题栏与页脚之间)
    lcd.fill_rect(0, 24, LCD_WIDTH - 1, 209, COLOR_BLACK);
    match page {
        PAGE_IMU => draw_imu_page_static(lcd, info.imu_ok, info.sd_ok),
        PAGE_SYS => draw_sys_page(lcd, info, led_on),
        PAGE_NET => draw_net_page(lcd, cfg),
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

/// 把 TF 卡文件 [skip, skip+len) 写入 W25Q128 的 wifi_image 分区
fn flash_write_file(
    flash: &mut W25q128,
    fs: &Fat32,
    sd: &mut SdCard,
    file: fat32::FileEntry,
    skip: u32,
    len: u32,
) -> bool {
    let base = wiced::WIFI_IMG_FLASH_ADDR;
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
            if !flash_write_file(flash, &fs, sd, file, 96, img_size) {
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

#[embassy_executor::main]
async fn main(sp: Spawner) {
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
            prediv: PllPreDiv::DIV1,
            mul: PllMul::MUL20,
            divp: None,
            divq: Some(PllQDiv::DIV4), // VCO 160MHz / 4 = 40MHz -> SDMMC1 内核时钟
            divr: Some(PllRDiv::DIV2),
        }),
        ..RccConfig::new()
    };
    // SDMMC1 内核时钟选择 PLL1_Q (40MHz); 本芯片 embassy 未支持 HSI48/CRS
    config.rcc.mux.clk48sel = embassy_stm32::rcc::mux::Clk48sel::PLL1_Q;
    let p = embassy_stm32::init(config);

    // RGB LED (共阳极, 低电平点亮): PE7=红 PE8=绿 PE9=蓝, 初始高电平全灭
    let red = Output::new(p.PE7, Level::High, Speed::Low);
    let green = Output::new(p.PE8, Level::High, Speed::Low);
    let blue = Output::new(p.PE9, Level::High, Speed::Low);

    // LCD: SPI3 (PB3=SCK, PB5=MOSI), DC=PB4, RST=PB6, CS=PD7, 背光=PB7
    let mut spi_cfg = SpiConfig::default();
    spi_cfg.frequency = Hertz(40_000_000);
    let spi = Spi::new_blocking_txonly(p.SPI3, p.PB3, p.PB5, spi_cfg);
    let mut lcd = Lcd::new(spi, p.PB4, p.PD7, p.PB6, p.PB7);
    lcd.init().await;
    defmt::info!("LCD init done");

    // ICM20608 I2C bit-bang: PC0=SCL, PC1=SDA (AD0 板上接地 -> 0x68)
    let mut imu = Icm20608::new(BitI2c::new(p.PC0, p.PC1));
    let id = imu.who_am_i();
    let imu_ok = imu.init();
    defmt::info!("ICM20608 who_am_i = {=u8:#x}, init ok = {}", id.unwrap_or(0), imu_ok);

    // 串口遥测: USART1 TX (PA9) -> ST-Link 虚拟串口 (/dev/ttyACM0), 115200 8N1
    let uart_cfg = UartConfig::default(); // baudrate = 115200
    let mut uart = match UartTx::new_blocking(p.USART1, p.PA9, uart_cfg) {
        Ok(u) => u,
        Err(_) => {
            defmt::error!("USART1 init failed");
            loop {
                Timer::after(Duration::from_secs(1)).await;
            }
        }
    };
    defmt::info!("USART1 telemetry ready at 115200");

    defmt::info!("WiFi: onboard AP6181 (BCM43362) on SDMMC1, WICED driver");

    // W25Q128 QSPI Flash: PE10=CLK, PE11=CS, PE12-15=IO0-3
    let qspi = w25q128::init_qspi(
        p.QUADSPI, p.PE12, p.PE13, p.PE14, p.PE15, p.PE10, p.PE11,
    );
    let mut flash = W25q128::new(qspi);
    let fid = flash.read_id();
    let flash_ok = fid == [0xEF, 0x40, 0x18];
    defmt::info!("flash jedec: {=u8:#x} {=u8:#x} {=u8:#x}", fid[0], fid[1], fid[2]);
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

    // AP6181 WiFi: PD1=WL_REG_ON 上电 (低->高), 然后 SDIO 枚举 + WICED 初始化
    let mut wifi_reg_on = Output::new(p.PD1, Level::Low, Speed::Low);
    Timer::after(Duration::from_millis(2)).await;
    wifi_reg_on.set_high();
    Timer::after(Duration::from_millis(20)).await;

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
                    let seed = u64::from_le_bytes([
                        wifi_mac[0], wifi_mac[1], wifi_mac[2], wifi_mac[3],
                        wifi_mac[4], wifi_mac[5], 0x5a, 0xa5,
                    ]);
                    net_stack = Some(net::NetStack::new(
                        wifi_mac,
                        node_cfg.server_host_str(),
                        node_cfg.server_port,
                        node_cfg.dns_server_str(),
                        seed,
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

    // 按键: KEY0=PD10 (下一页), KEY1=PD9 (RGB 灯开关), KEY2=PD8 (上一页)
    let key0 = Input::new(p.PD10, Pull::Up);
    let key1 = Input::new(p.PD9, Pull::Up);
    let key2 = Input::new(p.PD8, Pull::Up);
    let mut prev_k0 = false;
    let mut prev_k1 = false;
    let mut prev_k2 = false;
    let mut page: u8 = PAGE_IMU;

    // 界面初始绘制
    lcd.fill_rect(0, 0, LCD_WIDTH - 1, LCD_HEIGHT - 1, COLOR_BLACK);
    draw_header(&mut lcd, page);
    draw_page(&mut lcd, page, &info, &node_cfg, LED_ENABLED.load(Ordering::Relaxed));
    draw_footer(&mut lcd, LED_ENABLED.load(Ordering::Relaxed));

    // LED 走马灯任务
    sp.spawn(led_chase(red, green, blue).unwrap());

    const VALUE_X: u16 = 136;

    // 主循环: 按键扫描 + 周期读取 IMU 刷新屏幕/遥测 + TF 卡热插拔检测
    let mut loops: u32 = 0;
    let mut sd_miss: u8 = 0;
    loop {
        // 按键扫描 (每 100ms 采样一次, 下降沿触发, 天然消抖)
        let k0 = key0.is_low();
        let k1 = key1.is_low();
        let k2 = key2.is_low();
        let mut page_changed = false;
        let mut led_changed = false;

        if k0 && !prev_k0 {
            page = (page + 1) % PAGE_COUNT;
            page_changed = true;
        }
        if k2 && !prev_k2 {
            page = if page == 0 { PAGE_COUNT - 1 } else { page - 1 };
            page_changed = true;
        }
        if k1 && !prev_k1 {
            let now = !LED_ENABLED.load(Ordering::Relaxed);
            LED_ENABLED.store(now, Ordering::Relaxed);
            led_changed = true;
        }
        prev_k0 = k0;
        prev_k1 = k1;
        prev_k2 = k2;

        if page_changed {
            defmt::info!("page -> {}/{}", page + 1, PAGE_COUNT);
            draw_header(&mut lcd, page);
            draw_page(&mut lcd, page, &info, &node_cfg, LED_ENABLED.load(Ordering::Relaxed));
            draw_footer(&mut lcd, LED_ENABLED.load(Ordering::Relaxed));
        }
        if led_changed {
            let on = LED_ENABLED.load(Ordering::Relaxed);
            defmt::info!("RGB LED -> {}", if on { "ON" } else { "OFF" });
            draw_footer(&mut lcd, on);
            if page == PAGE_SYS {
                show_led_row(&mut lcd, 34 + 6 * 21, on);
            }
        }

        if let Some(d) = imu.read_all() {
            if page == PAGE_IMU {
                show_value(&mut lcd, VALUE_X, 52, format_args!("{:>7}", d.accel_x));
                show_value(&mut lcd, VALUE_X, 74, format_args!("{:>7}", d.accel_y));
                show_value(&mut lcd, VALUE_X, 96, format_args!("{:>7}", d.accel_z));
                show_value(&mut lcd, VALUE_X, 118, format_args!("{:>7}", d.gyro_x));
                show_value(&mut lcd, VALUE_X, 140, format_args!("{:>7}", d.gyro_y));
                show_value(&mut lcd, VALUE_X, 162, format_args!("{:>7}", d.gyro_z));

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
        if let Some(net) = net_stack.as_deref_mut() {
            net.poll();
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
        if page == PAGE_NET {
            update_net_dynamic(&mut lcd);
        }

        // TF 卡热插拔检测: 本板卡座没有 CD 引脚，靠 SPI 轮询 (约每 500ms)
        loops = loops.wrapping_add(1);
        if loops % 5 == 0 {
            if sd.initialized() {
                if sd.is_card_present() {
                    sd_miss = 0;
                } else {
                    sd_miss = sd_miss.saturating_add(1);
                    if sd_miss >= 2 {
                        sd_miss = 0;
                        sd.invalidate();
                        info.sd_ok = false;
                        info.sd_type = 0;
                        info.sd_sectors = 0;
                        info.cfg_ok = false;
                        info.fw_status = FW_UNKNOWN;
                        node_cfg = NodeConfig::new();
                        defmt::warn!("TF card removed");
                        refresh_sd_ui(&mut lcd, page, &info, &node_cfg, LED_ENABLED.load(Ordering::Relaxed));
                    }
                }
            } else if loops % 10 == 0 && sd.init() {
                defmt::info!("TF card inserted");
                handle_sd_mounted(&mut sd, &mut flash, &mut info, &mut node_cfg);
                refresh_sd_ui(&mut lcd, page, &info, &node_cfg, LED_ENABLED.load(Ordering::Relaxed));
            }
        }
        Timer::after(Duration::from_millis(100)).await;
    }
}

/// ESP8266 网络任务: 连 WiFi -> 连桌面端 TCP -> 逐帧转发 IMU 数据
#[embassy_executor::task]
async fn led_chase(mut red: Output<'static>, mut green: Output<'static>, mut blue: Output<'static>) {
    // RGB 共阳极: 低电平点亮, 高电平熄灭
    loop {
        if !LED_ENABLED.load(Ordering::Relaxed) {
            red.set_high();
            green.set_high();
            blue.set_high();
            Timer::after(Duration::from_millis(50)).await;
            continue;
        }
        // 红灯
        red.set_low();
        green.set_high();
        blue.set_high();
        Timer::after(Duration::from_millis(150)).await;
        if !LED_ENABLED.load(Ordering::Relaxed) {
            continue;
        }
        // 绿灯
        red.set_high();
        green.set_low();
        blue.set_high();
        Timer::after(Duration::from_millis(150)).await;
        if !LED_ENABLED.load(Ordering::Relaxed) {
            continue;
        }
        // 蓝灯
        red.set_high();
        green.set_high();
        blue.set_low();
        Timer::after(Duration::from_millis(150)).await;
    }
}
