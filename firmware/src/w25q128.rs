#![allow(dead_code)]

//! W25Q128 QSPI Flash 驱动 (16MB, 0xEF4018)
//! 引脚: PE10=CLK, PE11=CS, PE12-15=IO0-3 (AF10), STM32 QUADSPI 外设
//! 使用 embassy-stm32 的 Qspi 阻塞模式驱动 (bank1 单线间接模式)

use embassy_stm32::Peri;
use embassy_stm32::mode::Blocking;
use embassy_stm32::peripherals::QUADSPI;
use embassy_stm32::qspi::enums::{
    AddressSize, ChipSelectHighTime, DummyCycles, FIFOThresholdLevel, MemorySize, QspiWidth,
    SampleShifting,
};
use embassy_stm32::qspi::{Config as QspiConfig, Qspi, TransferConfig};

pub type QspiBus = Qspi<'static, QUADSPI, Blocking>;

pub const W25Q128_SIZE: usize = 16 * 1024 * 1024;
pub const PAGE_SIZE: usize = 256;
pub const SECTOR_SIZE: usize = 4096;

const CMD_WRITE_ENABLE: u8 = 0x06;
const CMD_READ_STATUS: u8 = 0x05;
const CMD_PAGE_PROGRAM: u8 = 0x02;
const CMD_READ_DATA: u8 = 0x03;
const CMD_ERASE_SECTOR: u8 = 0x20;
const CMD_JEDEC_ID: u8 = 0x9F;

pub struct W25q128 {
    qspi: QspiBus,
}

impl W25q128 {
    pub fn new(qspi: QspiBus) -> Self {
        Self { qspi }
    }

    fn transfer(instruction: u8, address: Option<u32>, dwidth: QspiWidth) -> TransferConfig {
        TransferConfig {
            iwidth: QspiWidth::SING,
            awidth: if address.is_some() {
                QspiWidth::SING
            } else {
                QspiWidth::NONE
            },
            dwidth,
            instruction,
            address,
            dummy: DummyCycles::_0,
        }
    }

    /// 读 JEDEC ID (厂商/类型/容量), W25Q128 应为 EF 40 18
    pub fn read_id(&mut self) -> [u8; 3] {
        let mut id = [0u8; 3];
        self.qspi
            .blocking_read(&mut id, Self::transfer(CMD_JEDEC_ID, None, QspiWidth::SING));
        id
    }

    /// 读状态寄存器 1
    pub fn read_status(&mut self) -> u8 {
        let mut s = [0u8; 1];
        self.qspi.blocking_read(
            &mut s,
            Self::transfer(CMD_READ_STATUS, None, QspiWidth::SING),
        );
        s[0]
    }

    /// 写使能 (页编程/擦除前调用)
    pub fn write_enable(&mut self) {
        self.qspi
            .blocking_command(Self::transfer(CMD_WRITE_ENABLE, None, QspiWidth::NONE));
    }

    /// 读数据 (线性地址)
    pub fn read(&mut self, addr: u32, buf: &mut [u8]) {
        self.qspi.blocking_read(
            buf,
            Self::transfer(CMD_READ_DATA, Some(addr), QspiWidth::SING),
        );
    }

    /// 页编程 (不超过 256 字节, 不跨页, 调用前无需 write_enable)
    pub fn write(&mut self, addr: u32, buf: &[u8]) {
        self.write_enable();
        self.qspi.blocking_write(
            buf,
            Self::transfer(CMD_PAGE_PROGRAM, Some(addr), QspiWidth::SING),
        );
    }

    /// 擦除 4KB 扇区
    pub fn erase_sector(&mut self, addr: u32) {
        self.write_enable();
        self.qspi.blocking_command(Self::transfer(
            CMD_ERASE_SECTOR,
            Some(addr),
            QspiWidth::NONE,
        ));
    }

    /// 轮询等待写/擦除完成 (WIP 位清零)
    pub fn wait_ready(&mut self) {
        while self.read_status() & 0x01 != 0 {
            crate::wwdg_pet();
        }
    }
}

/// 初始化 QUADSPI 外设并返回驱动句柄
pub fn init_qspi(
    peri: Peri<'static, QUADSPI>,
    d0: Peri<'static, impl embassy_stm32::qspi::BK1D0Pin<QUADSPI>>,
    d1: Peri<'static, impl embassy_stm32::qspi::BK1D1Pin<QUADSPI>>,
    d2: Peri<'static, impl embassy_stm32::qspi::BK1D2Pin<QUADSPI>>,
    d3: Peri<'static, impl embassy_stm32::qspi::BK1D3Pin<QUADSPI>>,
    sck: Peri<'static, impl embassy_stm32::qspi::SckPin<QUADSPI>>,
    nss: Peri<'static, impl embassy_stm32::qspi::BK1NSSPin<QUADSPI>>,
) -> QspiBus {
    let mut cfg = QspiConfig::default();
    cfg.memory_size = MemorySize::_16MiB;
    cfg.address_size = AddressSize::_24bit;
    cfg.prescaler = 1; // 80MHz / (1+1) = 40MHz (W25Q128 最大 104MHz)
    cfg.fifo_threshold = FIFOThresholdLevel::_4Bytes;
    cfg.cs_high_time = ChipSelectHighTime::_4Cycle;
    cfg.sample_shifting = SampleShifting::HalfCycle;
    Qspi::new_blocking_bank1(peri, d0, d1, d2, d3, sck, nss, cfg)
}

/// 直接读 QSPI Flash (供 WICED 固件加载回调在同步上下文使用; 依赖已初始化的 QUADSPI 配置)
pub fn read_raw(addr: u32, buf: &mut [u8]) {
    if buf.is_empty() {
        return;
    }
    let regs = embassy_stm32::pac::QUADSPI;
    regs.fcr().write(|w| {
        w.set_csmf(true);
        w.set_ctcf(true);
        w.set_ctef(true);
        w.set_ctof(true);
    });
    while regs.sr().read().busy() {}
    regs.dlr().write(|w| w.set_dl(buf.len() as u32 - 1));
    regs.ccr().write(|w| {
        w.set_fmode(0); // 间接写阶段仅做配置
        w.set_imode(1); // 单线指令
        w.set_instruction(0x03);
        w.set_admode(1); // 单线地址
        w.set_adsize(2); // 24-bit
        w.set_dmode(1); // 单线数据
        w.set_abmode(0);
        w.set_dcyc(0);
    });
    regs.ar().write(|w| w.set_address(addr));
    let cur = regs.ar().read().address();
    regs.ccr().modify(|w| w.set_fmode(1)); // 切到间接读
    regs.ar().write(|w| w.set_address(cur));
    for b in buf.iter_mut() {
        loop {
            let sr = regs.sr().read();
            if sr.tcf() || sr.flevel() != 0 {
                break;
            }
        }
        *b = unsafe { (regs.dr().as_ptr() as *mut u8).read_volatile() };
    }
    while !regs.sr().read().tcf() {}
    regs.fcr().modify(|w| w.set_ctcf(true));
}
