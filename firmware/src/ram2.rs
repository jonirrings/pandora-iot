//! SRAM2 (RAM2) 链接器管理段支持
//!
//! `memory.x` 定义了 `NOLOAD` 的 `.ram2` 段并放在 RAM2 区域，所有 RAM2 缓冲区
//! (JPEG 工作内存、音频缓冲) 通过 `#[link_section = ".ram2"]` 由链接器统一分配；
//! 链接脚本在 RAM2 溢出时直接报错，map 文件/ELF 中也能看到对应符号与占用。

unsafe extern "C" {
    static __sram2: u8;
    static __eram2: u8;
}

/// 启动早期清零整个 `.ram2` 段 (NOLOAD 段不会被 cortex-m-rt 启动代码自动清零)
pub fn clear_all() {
    let start = core::ptr::addr_of!(__sram2) as *mut u8;
    let end = core::ptr::addr_of!(__eram2) as *const u8;
    let len = (end as usize).saturating_sub(start as usize);
    if len > 0 {
        unsafe {
            core::ptr::write_bytes(start, 0, len);
        }
    }
    defmt::info!("RAM2: .ram2 section cleared {} bytes", len as u32);
}
