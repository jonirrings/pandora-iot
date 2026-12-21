#![allow(dead_code)]

//! 实验 24: STM32L475 内部 Flash 模拟 EEPROM
//! 使用应用分区末尾保留的 2KB 扇区 (0x0807F800..0x08080000)，
//! 写入前整页擦除，再以 8 字节双字对齐方式写入带魔数/长度/CRC32 的记录。
//! 注意: memory.x 已将应用 Flash 缩小为 446KB，bootloader 同步限制最大 446KB，
//! 避免串口 IAP 擦写该 EEPROM 保留页。

use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use embassy_stm32::flash::{Blocking, Flash};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::blocking_mutex::Mutex;

pub const FLASH_BASE: u32 = 0x0800_0000;
pub const EEPROM_BASE: u32 = 0x0807_F800;
pub const EEPROM_OFFSET: u32 = EEPROM_BASE - FLASH_BASE;
pub const PAGE_SIZE: u32 = 2048;
pub const DATA_MAX: usize = 96;
pub static EEPROM_VALID: AtomicBool = AtomicBool::new(false);
pub static EEPROM_LEN: AtomicU32 = AtomicU32::new(0);

struct Cache {
    len: usize,
    data: [u8; DATA_MAX],
}
static CACHE: Mutex<CriticalSectionRawMutex, RefCell<Cache>> = Mutex::new(RefCell::new(Cache {
    len: 0,
    data: [0u8; DATA_MAX],
}));

fn cache_set(data: &[u8]) {
    CACHE.lock(|cell| {
        let mut c = cell.borrow_mut();
        let n = data.len().min(DATA_MAX);
        c.len = n;
        c.data = [0u8; DATA_MAX];
        c.data[..n].copy_from_slice(&data[..n]);
    });
}

fn cache_clear() {
    CACHE.lock(|cell| {
        let mut c = cell.borrow_mut();
        c.len = 0;
        c.data = [0u8; DATA_MAX];
    });
}
const HEADER_LEN: usize = 16;
const RECORD_LEN: usize = HEADER_LEN + DATA_MAX; // 144 字节，8 字节对齐
const MAGIC: &[u8; 4] = b"PEE1";

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn u32_le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

/// 读取 EEPROM 记录；返回 (数据长度, 数据缓冲) 或 None (空/损坏)
pub fn read(flash: &mut Flash<'static, Blocking>) -> Option<(usize, [u8; DATA_MAX])> {
    let mut buf = [0u8; RECORD_LEN];
    flash
        .blocking_read(EEPROM_OFFSET, &mut buf)
        .ok()?;
    if &buf[0..4] != MAGIC {
        EEPROM_VALID.store(false, Ordering::Relaxed);
        cache_clear();
        return None;
    }
    let len = u32_le(&buf[8..12]) as usize;
    if len > DATA_MAX {
        EEPROM_VALID.store(false, Ordering::Relaxed);
        cache_clear();
        return None;
    }
    let stored_crc = u32_le(&buf[12..16]);
    let calc_crc = crc32(&buf[HEADER_LEN..HEADER_LEN + len]);
    if stored_crc != calc_crc {
        EEPROM_VALID.store(false, Ordering::Relaxed);
        cache_clear();
        return None;
    }
    let mut data = [0u8; DATA_MAX];
    data[..len].copy_from_slice(&buf[HEADER_LEN..HEADER_LEN + len]);
    EEPROM_VALID.store(true, Ordering::Relaxed);
    EEPROM_LEN.store(len as u32, Ordering::Relaxed);
    cache_set(&data[..len]);
    Some((len, data))
}

/// 写入一段文本到 EEPROM (最大 96 字节)，整页擦除后写入 112 字节记录并回读校验
pub fn write(flash: &mut Flash<'static, Blocking>, text: &[u8]) -> Result<usize, ()> {
    let len = text.len().min(DATA_MAX);
    let mut rec = [0u8; RECORD_LEN];
    rec[0..4].copy_from_slice(MAGIC);
    rec[4..8].copy_from_slice(&1u32.to_le_bytes()); // version
    rec[8..12].copy_from_slice(&(len as u32).to_le_bytes());
    let crc = crc32(&text[..len]);
    rec[12..16].copy_from_slice(&crc.to_le_bytes());
    rec[HEADER_LEN..HEADER_LEN + len].copy_from_slice(&text[..len]);

    crate::wwdg_pet();
    flash
        .blocking_erase(EEPROM_OFFSET, EEPROM_OFFSET + PAGE_SIZE)
        .map_err(|_| ())?;
    crate::wwdg_pet();
    flash
        .blocking_write(EEPROM_OFFSET, &rec)
        .map_err(|_| ())?;
    crate::wwdg_pet();
    // 回读校验
    let mut check = [0u8; RECORD_LEN];
    flash
        .blocking_read(EEPROM_OFFSET, &mut check)
        .map_err(|_| ())?;
    if check != rec {
        return Err(());
    }
    EEPROM_VALID.store(true, Ordering::Relaxed);
    EEPROM_LEN.store(len as u32, Ordering::Relaxed);
    cache_set(&text[..len]);
    Ok(len)
}

/// 清空 EEPROM 页 (擦除为全 0xFF)
pub fn clear(flash: &mut Flash<'static, Blocking>) -> bool {
    crate::wwdg_pet();
    let ok = flash
        .blocking_erase(EEPROM_OFFSET, EEPROM_OFFSET + PAGE_SIZE)
        .is_ok();
    if ok {
        EEPROM_VALID.store(false, Ordering::Relaxed);
        EEPROM_LEN.store(0, Ordering::Relaxed);
        cache_clear();
    }
    crate::wwdg_pet();
    ok
}

pub fn format_text(len: usize, data: &[u8; DATA_MAX]) -> crate::state::LineBuf {
    let mut lb = crate::state::LineBuf::new();
    let s = core::str::from_utf8(&data[..len]).unwrap_or("<binary>");
    let _ = core::fmt::write(&mut lb, format_args!("{}", s));
    lb
}

pub fn valid() -> bool {
    EEPROM_VALID.load(Ordering::Relaxed)
}

pub fn len() -> u32 {
    EEPROM_LEN.load(Ordering::Relaxed)
}

/// 返回缓存中的 EEPROM 文本 (供 UI 页面显示，无需再次读 Flash)
pub fn cached_text() -> crate::state::LineBuf {
    let len = EEPROM_LEN.load(Ordering::Relaxed) as usize;
    let mut lb = crate::state::LineBuf::new();
    if !EEPROM_VALID.load(Ordering::Relaxed) || len == 0 {
        return lb;
    }
    CACHE.lock(|cell| {
        let c = cell.borrow();
        let n = c.len.min(len).min(DATA_MAX);
        if let Ok(s) = core::str::from_utf8(&c.data[..n]) {
            let _ = core::fmt::write(&mut lb, format_args!("{}", s));
        }
    });
    lb
}
