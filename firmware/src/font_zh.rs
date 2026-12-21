#![allow(dead_code)]

//! UTF-8/Unicode 16x16 中文点阵字库读取 (存储在 W25Q128 QSPI Flash)
//! 文件: TF 卡 SYSTEM/FONT/FONT16_U.BIN，格式 PFNT (见 sdcard/SYSTEM/FONT/README.txt)
//! 索引: Unicode BMP 65536 项 u16 平坦表；字模 32 字节/字

use core::sync::atomic::{AtomicBool, Ordering};

pub const FONT_FLASH_ADDR: u32 = 0x200000;
pub const FONT_MAX_SIZE: u32 = 1024 * 1024;
pub const FONT_INDEX_OFFSET: u32 = 32;
pub const FONT_INDEX_ENTRIES: u32 = 65536;
pub const FONT_GLYPH_OFFSET: u32 = 32 + FONT_INDEX_ENTRIES * 2;
pub const FONT_GLYPH_BYTES: u32 = 32;

static FONT_READY: AtomicBool = AtomicBool::new(false);

fn parse_header(hdr: &[u8]) -> Option<u32> {
    if hdr.len() < 32 || &hdr[0..4] != b"PFNT" {
        return None;
    }
    let version = u16::from_le_bytes([hdr[4], hdr[5]]);
    let width = hdr[6];
    let height = hdr[7];
    let glyph_bytes = u16::from_le_bytes([hdr[8], hdr[9]]);
    let index_entry_bytes = u16::from_le_bytes([hdr[10], hdr[11]]);
    let glyph_count = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
    let index_offset = u32::from_le_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]);
    let glyph_offset = u32::from_le_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);
    if version != 1
        || width != 16
        || height != 16
        || glyph_bytes != FONT_GLYPH_BYTES as u16
        || index_entry_bytes != 2
        || glyph_count == 0
        || index_offset != FONT_INDEX_OFFSET
        || glyph_offset != FONT_GLYPH_OFFSET
    {
        return None;
    }
    let total = glyph_offset.checked_add(glyph_count.checked_mul(FONT_GLYPH_BYTES)?)?;
    if total > FONT_MAX_SIZE {
        return None;
    }
    Some(total)
}

pub fn validate_header(hdr: &[u8], file_size: u32) -> bool {
    match parse_header(hdr) {
        Some(total) => file_size >= total,
        None => false,
    }
}

/// 校验 W25Q128 中的字库头并更新就绪标志
pub fn probe() -> bool {
    let mut hdr = [0u8; 32];
    crate::w25q128::read_raw(FONT_FLASH_ADDR, &mut hdr);
    let ok = parse_header(&hdr).is_some();
    FONT_READY.store(ok, Ordering::Relaxed);
    ok
}

pub fn ready() -> bool {
    FONT_READY.load(Ordering::Relaxed)
}

pub fn glyph_count() -> u32 {
    let mut hdr = [0u8; 16];
    crate::w25q128::read_raw(FONT_FLASH_ADDR, &mut hdr);
    u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]])
}

/// 按 Unicode 码点读取 16x16 字模 (32 字节, 16 行 x 2 字节, MSB 在左)
pub fn get_glyph(cp: u32, out: &mut [u8; 32]) -> bool {
    if !ready() || cp > 0xFFFF {
        return false;
    }
    let mut idx = [0u8; 2];
    crate::w25q128::read_raw(FONT_FLASH_ADDR + FONT_INDEX_OFFSET + cp * 2, &mut idx);
    let gid = u16::from_le_bytes(idx);
    if gid == 0xFFFF {
        return false;
    }
    crate::w25q128::read_raw(
        FONT_FLASH_ADDR + FONT_GLYPH_OFFSET + gid as u32 * FONT_GLYPH_BYTES,
        out,
    );
    true
}
