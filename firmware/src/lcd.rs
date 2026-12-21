#![allow(dead_code)]

//! LCD 驱动: 240x240 ST7789 系面板
//! SPI3: PB3=SCK, PB5=MOSI; 控制脚: PB4=DC, PB6=RST, PD7=CS, PB7=背光
//! 初始化序列移植自正点原子实验10 TFTLCD显示实验 (lcd.c)

use embassy_stm32::Peri;
use embassy_stm32::gpio::{Level, Output, Speed};
use embassy_stm32::mode::Blocking;
use embassy_stm32::spi::Spi;
use embassy_stm32::spi::mode::Master;
use embassy_time::{Duration, Timer};

use crate::font::FONT_1608;
use crate::font_zh;

#[inline(always)]
fn lcd_delay() {
    for _ in 0..16 {
        cortex_m::asm::nop();
    }
}

pub const LCD_WIDTH: u16 = 240;
pub const LCD_HEIGHT: u16 = 240;

// 16 位 RGB565 颜色
pub const COLOR_WHITE: u16 = 0xFFFF;
pub const COLOR_BLACK: u16 = 0x0000;
pub const COLOR_BLUE: u16 = 0x001F;
pub const COLOR_RED: u16 = 0xF800;
pub const COLOR_GREEN: u16 = 0x07E0;
pub const COLOR_YELLOW: u16 = 0xFFE0;
pub const COLOR_CYAN: u16 = 0x07FF;
pub const COLOR_MAGENTA: u16 = 0xF81F;
/// 标题栏背景色: 柔和低饱和蓝灰 RGB565 (40,76,104)，替代刺眼的纯蓝
pub const COLOR_HEADER_BG: u16 = 0x2A6D;

/// 文本字符缓存: 直接映射表, 每项 8 字节压缩保存 (x, y, codepoint, fg_id, bg_id, wide)
/// 支持 8x16 ASCII 和 16x16 UTF-8 中文字符的脏更新
const CHAR_CACHE_SIZE: usize = 512;
const COLOR_ID_UNKNOWN: u8 = 0xFF;

fn color_id(color: u16) -> u8 {
    match color {
        COLOR_BLACK => 0,
        COLOR_BLUE => 1,
        COLOR_RED => 2,
        COLOR_GREEN => 3,
        COLOR_YELLOW => 4,
        COLOR_CYAN => 5,
        COLOR_WHITE => 6,
        COLOR_MAGENTA => 7,
        COLOR_HEADER_BG => 8,
        _ => COLOR_ID_UNKNOWN,
    }
}

pub struct Lcd {
    spi: Spi<'static, Blocking, Master>,
    dc: Output<'static>,
    cs: Output<'static>,
    rst: Output<'static>,
    bl: Output<'static>,
    char_cache: [u64; CHAR_CACHE_SIZE],
}

impl Lcd {
    pub fn new(
        spi: Spi<'static, Blocking, Master>,
        dc: Peri<'static, impl embassy_stm32::gpio::Pin>,
        cs: Peri<'static, impl embassy_stm32::gpio::Pin>,
        rst: Peri<'static, impl embassy_stm32::gpio::Pin>,
        bl: Peri<'static, impl embassy_stm32::gpio::Pin>,
    ) -> Self {
        let rst = Output::new(rst, Level::Low, Speed::High);
        let bl = Output::new(bl, Level::Low, Speed::High);
        let dc = Output::new(dc, Level::High, Speed::VeryHigh);
        let cs = Output::new(cs, Level::High, Speed::VeryHigh);
        Self {
            spi,
            dc,
            cs,
            rst,
            bl,
            char_cache: [0; CHAR_CACHE_SIZE],
        }
    }

    /// ST7789 初始化序列 (移植自 C 例程)
    pub async fn init(&mut self) {
        // 硬件复位: RST 低 120ms 后拉高
        self.rst.set_low();
        self.cs.set_high();
        Timer::after(Duration::from_millis(120)).await;
        self.rst.set_high();
        Timer::after(Duration::from_millis(120)).await;
        // 官方例程整个初始化/刷新期间 CS 保持低电平; 本 SPI3 只挂 LCD, 直接拉低常驻
        self.cs.set_low();
        self.dc.set_high();
        self.bl.set_high();

        // Sleep Out 后必须等 120ms 电源稳定, 再发后续寄存器配置
        self.write_cmd(0x11);
        Timer::after(Duration::from_millis(120)).await;

        // 寄存器初始化表按列手工对齐, 避免 rustfmt 打乱注释与 Gamma 参数分组
        #[rustfmt::skip]
        let cmds: &[(u8, &[u8])] = &[
            (0x36, &[0x00]),                        // Memory Data Access Control
            (0x3A, &[0x65]),                        // RGB 5-6-5
            (0xB2, &[0x0C, 0x0C, 0x00, 0x33, 0x33]), // Porch
            (0xB7, &[0x72]),                        // Gate Control
            (0xBB, &[0x3D]),                        // VCOM
            (0xC0, &[0x2C]),                        // LCM Control
            (0xC2, &[0x01]),                        // VDV/VRH enable
            (0xC3, &[0x19]),                        // VRH
            (0xC4, &[0x20]),                        // VDV
            (0xC6, &[0x0F]),                        // Frame Rate 60MHz
            (0xD0, &[0xA4, 0xA1]),                   // Power Control 1
            (0xE0, &[                               // Positive Gamma
                0xD0, 0x04, 0x0D, 0x11, 0x13, 0x2B, 0x3F, 0x54, 0x4C, 0x18, 0x0D, 0x0B, 0x1F,
                0x23,
            ]),
            (0xE1, &[                               // Negative Gamma
                0xD0, 0x04, 0x0C, 0x11, 0x13, 0x2C, 0x3F, 0x44, 0x51, 0x2F, 0x1F, 0x1F, 0x20,
                0x23,
            ]),
            (0x21, &[]), // Display Inversion On
            (0x29, &[]), // Display On
        ];
        for (cmd, data) in cmds {
            self.write_cmd(*cmd);
            for &b in *data {
                self.write_data(b);
            }
        }
        Timer::after(Duration::from_millis(120)).await;
        // 全屏清白
        self.fill_rect(0, 0, LCD_WIDTH - 1, LCD_HEIGHT - 1, COLOR_WHITE);
    }

    fn write_cmd(&mut self, cmd: u8) {
        self.dc.set_low();
        lcd_delay();
        let _ = self.spi.blocking_write(&[cmd]);
        lcd_delay();
    }

    fn write_data(&mut self, data: u8) {
        self.dc.set_high();
        lcd_delay();
        let _ = self.spi.blocking_write(&[data]);
        lcd_delay();
    }

    /// 背光开关 (PB7: 高电平亮)
    pub fn set_backlight(&mut self, on: bool) {
        if on {
            self.bl.set_high();
        } else {
            self.bl.set_low();
        }
    }

    /// 设置GRAM窗口 (列地址 0x2A, 页地址 0x2B)
    fn set_window(&mut self, x0: u16, y0: u16, x1: u16, y1: u16) {
        self.write_cmd(0x2A);
        self.write_data((x0 >> 8) as u8);
        self.write_data(x0 as u8);
        self.write_data((x1 >> 8) as u8);
        self.write_data(x1 as u8);
        self.write_cmd(0x2B);
        self.write_data((y0 >> 8) as u8);
        self.write_data(y0 as u8);
        self.write_data((y1 >> 8) as u8);
        self.write_data(y1 as u8);
    }

    /// 写入像素数据块 (RGB565 大端), 期间保持 CS 低
    fn write_pixels(&mut self, pixels: &[u16]) {
        self.dc.set_high();
        lcd_delay();
        let mut bytes = [0u8; 512];
        let mut idx = 0;
        for &p in pixels {
            if idx + 2 > bytes.len() {
                let _ = self.spi.blocking_write(&bytes[..idx]);
                idx = 0;
            }
            bytes[idx] = (p >> 8) as u8;
            bytes[idx + 1] = p as u8;
            idx += 2;
        }
        if idx > 0 {
            let _ = self.spi.blocking_write(&bytes[..idx]);
        }
        lcd_delay();
        // LCD 整屏刷新是阻塞的, 顺手喂 WWDG, 避免按键翻页时触发看门狗复位
        crate::wwdg_pet();
    }

    fn char_cache_index(x: u16, y: u16) -> usize {
        let h = ((x as usize >> 3).wrapping_mul(0x9E37_79B1))
            ^ ((y as usize).wrapping_mul(0x85EB_CA6B));
        (h ^ (h >> 16)) & (CHAR_CACHE_SIZE - 1)
    }

    fn pack_char_key(x: u16, y: u16, cp: u32, fg: u16, bg: u16, wide: bool) -> u64 {
        let fg_id = color_id(fg);
        let bg_id = color_id(bg);
        if fg_id == COLOR_ID_UNKNOWN || bg_id == COLOR_ID_UNKNOWN {
            return 0;
        }
        (x as u64 & 0xFF)
            | ((y as u64 & 0xFF) << 8)
            | (((cp & 0xFFFF_FFFF) as u64) << 16)
            | ((fg_id as u64) << 48)
            | ((bg_id as u64) << 52)
            | ((wide as u64) << 56)
    }

    /// 矩形区域被覆盖后, 失效与其相交的所有字符缓存项
    fn invalidate_char_cache_rect(&mut self, x0: u16, y0: u16, x1: u16, y1: u16) {
        for entry in self.char_cache.iter_mut() {
            let key = *entry;
            if key == 0 {
                continue;
            }
            let cx = (key & 0xFF) as u16;
            let cy = ((key >> 8) & 0xFF) as u16;
            let cw = if (key >> 56) & 1 != 0 { 16 } else { 8 };
            if cx < x1.saturating_add(cw)
                && cx.saturating_add(cw) > x0
                && cy < y1.saturating_add(16)
                && cy.saturating_add(16) > y0
            {
                *entry = 0;
            }
        }
    }

    /// 整行写入 RGB565 像素 (图片显示用，y 为行坐标)
    pub fn draw_rgb565_row(&mut self, y: u16, pixels: &[u16]) {
        if y >= LCD_HEIGHT || pixels.is_empty() || pixels.len() > LCD_WIDTH as usize {
            return;
        }
        let x1 = (pixels.len() - 1) as u16;
        self.invalidate_char_cache_rect(0, y, x1, y);
        self.set_window(0, y, x1, y);
        self.write_cmd(0x2C);
        self.write_pixels(pixels);
    }

    /// 填充矩形 (分块写入, 避免大缓冲区)
    pub fn fill_rect(&mut self, x0: u16, y0: u16, x1: u16, y1: u16, color: u16) {
        self.invalidate_char_cache_rect(x0, y0, x1, y1);
        self.set_window(x0, y0, x1, y1);
        self.write_cmd(0x2C); // GRAM 写入
        let w = x1 - x0 + 1;
        let h = y1 - y0 + 1;
        let total = (w as usize) * (h as usize);
        let mut chunk = [0u16; 256];
        let mut left = total;
        while left > 0 {
            let n = chunk.len().min(left);
            for c in chunk[..n].iter_mut() {
                *c = color;
            }
            self.write_pixels(&chunk[..n]);
            left -= n;
        }
    }

    /// 显示单个 8x16 ASCII 字符 (对应官方 LCD_ShowChar size=16)
    pub fn show_char(&mut self, x: u16, y: u16, ch: u8, fg: u16, bg: u16) {
        if !(0x20..=0x7E).contains(&ch) || x + 8 > LCD_WIDTH || y + 16 > LCD_HEIGHT {
            return;
        }
        let key = Self::pack_char_key(x, y, ch as u32, fg, bg, false);
        let slot = Self::char_cache_index(x, y);
        if key != 0 && self.char_cache[slot] == key {
            return; // 该字符单元内容完全未变, 跳过 SPI 写入
        }
        self.invalidate_char_cache_rect(x, y, x + 7, y + 15);
        let glyph = &FONT_1608[(ch - 0x20) as usize];
        self.set_window(x, y, x + 7, y + 15);
        self.write_cmd(0x2C); // GRAM 写入
        let mut pixels = [0u16; 128];
        for row in 0..16 {
            let bits = glyph[row];
            for col in 0..8 {
                pixels[row * 8 + col] = if bits & (0x80 >> col) != 0 { fg } else { bg };
            }
        }
        self.write_pixels(&pixels);
        if key != 0 {
            self.char_cache[slot] = key;
        }
    }

    /// 显示 16x16 Unicode 中文字符 (UTF-8 解码后的码点)
    pub fn show_wide_char(&mut self, x: u16, y: u16, cp: u32, fg: u16, bg: u16) {
        if x + 16 > LCD_WIDTH || y + 16 > LCD_HEIGHT {
            return;
        }
        let key = Self::pack_char_key(x, y, cp, fg, bg, true);
        let slot = Self::char_cache_index(x, y);
        if key != 0 && self.char_cache[slot] == key {
            return;
        }
        let mut glyph = [0u8; 32];
        let ok = font_zh::get_glyph(cp, &mut glyph);
        // 宽字符右半可能被此前绘制的 ASCII 覆盖: 写入前清掉所有相交缓存项
        self.invalidate_char_cache_rect(x, y, x + 15, y + 15);
        self.set_window(x, y, x + 15, y + 15);
        self.write_cmd(0x2C);
        let mut pixels = [0u16; 256];
        if ok {
            for row in 0..16 {
                let bits = u16::from_be_bytes([glyph[row * 2], glyph[row * 2 + 1]]);
                for col in 0..16 {
                    pixels[row * 16 + col] = if bits & (0x8000 >> col) != 0 { fg } else { bg };
                }
            }
        } else {
            // 字库缺失时显示空心方框占位
            for row in 0..16 {
                for col in 0..16 {
                    let border = row == 0 || row == 15 || col == 0 || col == 15;
                    pixels[row * 16 + col] = if border { fg } else { bg };
                }
            }
        }
        self.write_pixels(&pixels);
        if key != 0 {
            self.char_cache[slot] = key;
        }
    }

    /// 显示 UTF-8 字符串: ASCII 8x16, 中文 16x16 (对应官方 LCD_ShowString)
    pub fn show_string(&mut self, start_x: u16, mut y: u16, s: &str, fg: u16, bg: u16) {
        let mut x = start_x;
        for ch in s.chars() {
            if ch == '\n' {
                y += 16;
                x = start_x;
                continue;
            }
            if ch == '\r' {
                continue;
            }
            let cp = ch as u32;
            if cp < 0x80 {
                if x + 8 > LCD_WIDTH || y + 16 > LCD_HEIGHT {
                    break;
                }
                self.show_char(x, y, cp as u8, fg, bg);
                x += 8;
            } else {
                if x + 16 > LCD_WIDTH || y + 16 > LCD_HEIGHT {
                    break;
                }
                self.show_wide_char(x, y, cp, fg, bg);
                x += 16;
            }
        }
    }
}
