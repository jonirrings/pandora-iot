#![allow(dead_code)]

//! 图片显示实验: 从 TF 卡 FAT32 读取 24-bit BMP 或基线 JPEG (240x240) 并绘制到 ST7789
//! BMP 逐行流式解析；JPEG 由 `jpeg` 模块逐 MCU 行解码，均为 240 行全屏输出。

use crate::fat32::Fat32;
use crate::jpeg;
use crate::lcd::{Lcd, LCD_HEIGHT, LCD_WIDTH};
use crate::sd_card::SdCard;

pub const JPEG_MAX_FILE: u32 = 32 * 1024;

/// 按扩展名分发: BMP / JPEG
pub fn draw_image(sd: &mut SdCard, lcd: &mut Lcd, path: &str) -> bool {
    let b = path.as_bytes();
    let is_jpg = (b.len() >= 4 && b[b.len() - 4..].eq_ignore_ascii_case(b".JPG"))
        || (b.len() >= 5 && b[b.len() - 5..].eq_ignore_ascii_case(b".JPEG"));
    if is_jpg {
        draw_jpeg(sd, lcd, path)
    } else {
        draw_bmp(sd, lcd, path)
    }
}

/// JPEG: 读取整个文件后调用轻量级基线解码器，逐行输出 RGB565 到 LCD
pub fn draw_jpeg(sd: &mut SdCard, lcd: &mut Lcd, path: &str) -> bool {
    let Some(fs) = Fat32::mount(sd) else {
        defmt::warn!("PIC: FAT32 mount failed");
        return false;
    };
    let Some(file) = fs.find_path(sd, path) else {
        defmt::warn!("PIC: file not found: {}", path);
        return false;
    };
    let Some(data) = fs.read_file_to_vec(sd, file, JPEG_MAX_FILE) else {
        defmt::warn!("PIC: JPEG read failed or > {} bytes", JPEG_MAX_FILE);
        return false;
    };
    let mut rows = 0u32;
    let ok = jpeg::decode(&data, |y, pixels| {
        lcd.draw_rgb565_row(y, pixels);
        crate::wwdg_pet();
        rows += 1;
        true
    });
    if ok && rows == LCD_HEIGHT as u32 {
        defmt::info!("PIC: JPEG drawn: {} ({} bytes)", path, file.size as u32);
        true
    } else {
        defmt::warn!("PIC: JPEG decode failed rows={}", rows);
        false
    }
}

fn rd16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn rd32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// 绘制 BMP 文件到 LCD；成功返回 true
pub fn draw_bmp(sd: &mut SdCard, lcd: &mut Lcd, path: &str) -> bool {
    let Some(fs) = Fat32::mount(sd) else {
        defmt::warn!("PIC: FAT32 mount failed");
        return false;
    };
    let Some(file) = fs.find_path(sd, path) else {
        defmt::warn!("PIC: file not found: {}", path);
        return false;
    };
    let mut hdr = [0u8; 54];
    if fs.read_file_into(sd, file, &mut hdr) != Some(54) || &hdr[0..2] != b"BM" {
        defmt::warn!("PIC: bad BMP header");
        return false;
    }
    let pixel_offset = rd32(&hdr, 10) as usize;
    let w = rd32(&hdr, 18) as i32;
    let h = rd32(&hdr, 22) as i32;
    let bpp = rd16(&hdr, 28);
    let comp = rd32(&hdr, 30);
    if w != LCD_WIDTH as i32
        || h.unsigned_abs() != LCD_HEIGHT as u32
        || bpp != 24
        || comp != 0
    {
        defmt::warn!(
            "PIC: unsupported BMP {}x{} bpp={} comp={}",
            w as i32,
            h as i32,
            bpp,
            comp
        );
        return false;
    }
    let top_down = h < 0;
    let row_bytes = LCD_WIDTH as usize * 3; // 240*3=720, 已满足 4 字节对齐
    let mut row_buf = [0u8; 720];
    let mut pixels = [0u16; LCD_WIDTH as usize];
    let mut row_pos = 0usize;
    let mut row_idx = 0usize;
    let ok = fs.stream_file(sd, file, pixel_offset as u32, |mut chunk| {
        while !chunk.is_empty() {
            let take = (row_bytes - row_pos).min(chunk.len());
            row_buf[row_pos..row_pos + take].copy_from_slice(&chunk[..take]);
            row_pos += take;
            chunk = &chunk[take..];
            if row_pos == row_bytes {
                if row_idx >= LCD_HEIGHT as usize {
                    return false;
                }
                for x in 0..LCD_WIDTH as usize {
                    let o = x * 3;
                    let b = row_buf[o] as u16;
                    let g = row_buf[o + 1] as u16;
                    let r = row_buf[o + 2] as u16;
                    pixels[x] = ((r & 0xF8) << 8) | ((g & 0xFC) << 3) | (b >> 3);
                }
                let y = if top_down {
                    row_idx
                } else {
                    LCD_HEIGHT as usize - 1 - row_idx
                };
                lcd.draw_rgb565_row(y as u16, &pixels);
                row_idx += 1;
                row_pos = 0;
            }
        }
        true
    });
    if ok && row_idx == LCD_HEIGHT as usize && row_pos == 0 {
        defmt::info!("PIC: BMP drawn: {} ({} bytes)", path, file.size as u32);
        true
    } else {
        defmt::warn!(
            "PIC: BMP stream failed rows={} remain={} ok={}",
            row_idx as u32,
            row_pos as u32,
            ok
        );
        false
    }
}
