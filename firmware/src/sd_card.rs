#![allow(dead_code)]

//! TF/SD 卡 SPI 模式驱动
//! 引脚: PA5=SCK, PA6=MISO, PA7=MOSI (SPI1), PC3=CS
//! 协议流程移植自正点原子实验26 HARDWARE/SD_CARD/sd_card.c

use embassy_stm32::gpio::{Output, Pull};
use embassy_stm32::mode::Blocking;
use embassy_stm32::spi::mode::Master;
use embassy_stm32::spi::{Config as SpiConfig, Spi};
use embassy_stm32::time::Hertz;

pub type SdSpiBus = Spi<'static, Blocking, Master>;

pub const SD_TYPE_ERR: u8 = 0x00;
pub const SD_TYPE_MMC: u8 = 0x01;
pub const SD_TYPE_V1: u8 = 0x02;
pub const SD_TYPE_V2: u8 = 0x04;
pub const SD_TYPE_V2HC: u8 = 0x06;

const CMD0: u8 = 0;
const CMD1: u8 = 1;
const CMD8: u8 = 8;
const CMD9: u8 = 9;
const CMD10: u8 = 10;
const CMD12: u8 = 12;
const CMD13: u8 = 13;
const CMD16: u8 = 16;
const CMD17: u8 = 17;
const CMD18: u8 = 18;
const CMD23: u8 = 23;
const CMD24: u8 = 24;
const CMD25: u8 = 25;
const CMD41: u8 = 41;
const CMD55: u8 = 55;
const CMD58: u8 = 58;

pub struct SdCard {
    spi: SdSpiBus,
    cs: Output<'static>,
    low_cfg: SpiConfig,
    high_cfg: SpiConfig,
    pub card_type: u8,
    pub sector_count: u32,
}

impl SdCard {
    pub fn new(spi: SdSpiBus, cs: Output<'static>) -> Self {
        let mut low_cfg = SpiConfig::default();
        low_cfg.frequency = Hertz(400_000);
        low_cfg.miso_pull = Pull::Up;
        let mut high_cfg = SpiConfig::default();
        high_cfg.frequency = Hertz(20_000_000);
        high_cfg.miso_pull = Pull::Up;
        Self {
            spi,
            cs,
            low_cfg,
            high_cfg,
            card_type: SD_TYPE_ERR,
            sector_count: 0,
        }
    }

    fn xfer(&mut self, byte: u8) -> u8 {
        let mut b = [byte];
        let _ = self.spi.blocking_transfer_in_place(&mut b);
        b[0]
    }

    fn set_speed(&mut self, high: bool) {
        if high {
            let _ = self.spi.set_config(&self.high_cfg);
        } else {
            let _ = self.spi.set_config(&self.low_cfg);
        }
    }

    fn dis_select(&mut self) {
        self.cs.set_high();
        self.xfer(0xFF); // 提供额外的 8 个时钟
    }

    fn wait_ready(&mut self) -> bool {
        for i in 0..0x0F_FFFF {
            // SD 卡内部写编程期间可能忙数十 ms, 必须持续喂 WWDG(25ms)
            if (i & 0x3F) == 0 {
                crate::wwdg_pet();
            }
            if self.xfer(0xFF) == 0xFF {
                return true;
            }
        }
        false
    }

    fn select(&mut self) -> bool {
        self.cs.set_low();
        if self.wait_ready() {
            true
        } else {
            self.dis_select();
            false
        }
    }

    fn send_cmd(&mut self, cmd: u8, arg: u32, crc: u8) -> u8 {
        self.dis_select();
        if !self.select() {
            return 0xFF;
        }
        self.xfer(cmd | 0x40);
        self.xfer((arg >> 24) as u8);
        self.xfer((arg >> 16) as u8);
        self.xfer((arg >> 8) as u8);
        self.xfer(arg as u8);
        self.xfer(crc);
        if cmd == CMD12 {
            self.xfer(0xFF); // skip stuff byte
        }
        let mut r1 = self.xfer(0xFF);
        let mut retry = 0x1F;
        while (r1 & 0x80) != 0 && retry > 0 {
            r1 = self.xfer(0xFF);
            retry -= 1;
        }
        r1
    }

    fn get_response(&mut self, expected: u8) -> bool {
        for i in 0..0xFFFF {
            if (i & 0x3F) == 0 {
                crate::wwdg_pet();
            }
            if self.xfer(0xFF) == expected {
                return true;
            }
        }
        false
    }

    /// 接收数据块: 等待起始令牌 0xFE, 读 len 字节 + 2 字节伪 CRC
    fn recv_data(&mut self, buf: &mut [u8]) -> bool {
        if !self.get_response(0xFE) {
            return false;
        }
        for b in buf.iter_mut() {
            *b = 0xFF;
        }
        let _ = self.spi.blocking_transfer_in_place(buf);
        self.xfer(0xFF);
        self.xfer(0xFF);
        true
    }

    fn read_sector_count(&mut self) -> u32 {
        let mut csd = [0u8; 16];
        if self.send_cmd(CMD9, 0, 0x01) != 0 {
            self.dis_select();
            return 0;
        }
        if !self.recv_data(&mut csd) {
            self.dis_select();
            return 0;
        }
        self.dis_select();
        if (csd[0] & 0xC0) == 0x40 {
            // CSD V2.0 (SDHC/SDXC)
            let csize = (csd[9] as u32) + ((csd[8] as u32) << 8) + 1;
            csize << 10
        } else {
            // CSD V1.0
            let n = (csd[5] & 15) as u32
                + ((csd[10] & 128) >> 7) as u32
                + (((csd[9] & 3) << 1) as u32)
                + 2;
            let csize = ((csd[8] >> 6) as u32)
                + ((csd[7] as u32) << 2)
                + (((csd[6] & 3) as u32) << 10)
                + 1;
            csize << (n - 9)
        }
    }

    /// 初始化 (低速率发 CMD0/CMD8/ACMD41, 完成后切高速率)
    pub fn init(&mut self) -> bool {
        self.cs.set_high();
        self.set_speed(false);
        for _ in 0..10 {
            self.xfer(0xFF); // 上电至少 74 个时钟
        }
        let mut r1 = 0xFF;
        for _ in 0..20 {
            r1 = self.send_cmd(CMD0, 0, 0x95);
            if r1 == 0x01 {
                break;
            }
        }
        self.card_type = SD_TYPE_ERR;
        if r1 == 0x01 {
            if self.send_cmd(CMD8, 0x1AA, 0x87) == 0x01 {
                // SD V2.0
                let mut buf = [0u8; 4];
                for b in buf.iter_mut() {
                    *b = self.xfer(0xFF);
                }
                if buf[2] == 0x01 && buf[3] == 0xAA {
                    let mut retry = 0x3FFFu32;
                    loop {
                        self.send_cmd(CMD55, 0, 0x01);
                        r1 = self.send_cmd(CMD41, 0x4000_0000, 0x01);
                        if (retry & 0x3F) == 0 {
                            crate::wwdg_pet();
                        }
                        if r1 == 0 || retry == 0 {
                            break;
                        }
                        retry -= 1;
                    }
                    if retry != 0 && self.send_cmd(CMD58, 0, 0x01) == 0 {
                        let mut ocr = [0u8; 4];
                        for b in ocr.iter_mut() {
                            *b = self.xfer(0xFF);
                        }
                        if ocr[0] & 0x40 != 0 {
                            self.card_type = SD_TYPE_V2HC;
                        } else {
                            self.card_type = SD_TYPE_V2;
                        }
                    }
                }
            } else {
                // SD V1.x / MMC V3
                self.send_cmd(CMD55, 0, 0x01);
                r1 = self.send_cmd(CMD41, 0, 0x01);
                if r1 <= 1 {
                    self.card_type = SD_TYPE_V1;
                    let mut retry = 0x3FFFu32;
                    loop {
                        self.send_cmd(CMD55, 0, 0x01);
                        r1 = self.send_cmd(CMD41, 0, 0x01);
                        if (retry & 0x3F) == 0 {
                            crate::wwdg_pet();
                        }
                        if r1 == 0 || retry == 0 {
                            break;
                        }
                        retry -= 1;
                    }
                    if retry == 0 || self.send_cmd(CMD16, 512, 0x01) != 0 {
                        self.card_type = SD_TYPE_ERR;
                    }
                } else {
                    self.card_type = SD_TYPE_MMC;
                    let mut retry = 0x3FFFu32;
                    loop {
                        r1 = self.send_cmd(CMD1, 0, 0x01);
                        if (retry & 0x3F) == 0 {
                            crate::wwdg_pet();
                        }
                        if r1 == 0 || retry == 0 {
                            break;
                        }
                        retry -= 1;
                    }
                    if retry == 0 || self.send_cmd(CMD16, 512, 0x01) != 0 {
                        self.card_type = SD_TYPE_ERR;
                    }
                }
            }
        }
        self.dis_select();
        self.set_speed(true);
        if self.card_type != SD_TYPE_ERR {
            self.sector_count = self.read_sector_count();
            true
        } else {
            false
        }
    }

    fn block_addr(&self, sector: u32) -> u32 {
        if self.card_type != SD_TYPE_V2HC {
            sector << 9
        } else {
            sector
        }
    }

    /// 读一个 512 字节扇区
    pub fn read_block(&mut self, sector: u32, buf: &mut [u8; 512]) -> bool {
        let r1 = self.send_cmd(CMD17, self.block_addr(sector), 0x01);
        let ok = r1 == 0 && self.recv_data(buf);
        self.dis_select();
        ok
    }

    /// 写一个 512 字节扇区
    pub fn write_block(&mut self, sector: u32, buf: &[u8; 512]) -> bool {
        let r1 = self.send_cmd(CMD24, self.block_addr(sector), 0x01);
        if r1 != 0 {
            self.dis_select();
            return false;
        }
        if !self.wait_ready() {
            self.dis_select();
            return false;
        }
        self.xfer(0xFE);
        let mut tmp = *buf;
        let _ = self.spi.blocking_transfer_in_place(&mut tmp);
        self.xfer(0xFF); // 伪 CRC
        self.xfer(0xFF);
        let resp = self.xfer(0xFF);
        let ok = (resp & 0x1F) == 0x05;
        if ok {
            self.wait_ready();
        }
        self.dis_select();
        ok
    }

    /// 开始连续多块读 (CMD18)，保持 CS 有效；随后用 read_next_block 逐块读取
    pub fn begin_read_blocks(&mut self, sector: u32) -> bool {
        self.send_cmd(CMD18, self.block_addr(sector), 0x01) == 0
    }

    /// 读取连续数据流中的下一个 512 字节块
    pub fn read_next_block(&mut self, buf: &mut [u8; 512]) -> bool {
        self.recv_data(buf)
    }

    /// 结束连续多块读 (CMD12)
    pub fn end_read_blocks(&mut self) {
        let _ = self.send_cmd(CMD12, 0, 0x01);
        self.dis_select();
    }

    /// 开始连续多块写 (CMD25)，保持 CS 有效；随后用 write_next_block 逐块写入
    pub fn begin_write_blocks(&mut self, sector: u32, blocks: u32) -> bool {
        if self.card_type != SD_TYPE_MMC {
            let _ = self.send_cmd(CMD55, 0, 0x01);
            let _ = self.send_cmd(CMD23, blocks, 0x01);
        }
        if self.send_cmd(CMD25, self.block_addr(sector), 0x01) != 0 {
            self.dis_select();
            return false;
        }
        true
    }

    /// 写入连续数据流中的下一个 512 字节块
    pub fn write_next_block(&mut self, buf: &[u8; 512]) -> bool {
        if !self.wait_ready() {
            return false;
        }
        self.xfer(0xFC);
        let mut tmp = *buf;
        let _ = self.spi.blocking_transfer_in_place(&mut tmp);
        self.xfer(0xFF); // 伪 CRC
        self.xfer(0xFF);
        let resp = self.xfer(0xFF);
        (resp & 0x1F) == 0x05
    }

    /// 结束连续多块写 (发送停止令牌 0xFD)
    pub fn end_write_blocks(&mut self, ok: bool) -> bool {
        let mut result = false;
        if ok && self.wait_ready() {
            self.xfer(0xFD);
            result = self.wait_ready();
        }
        self.dis_select();
        result
    }

    /// 是否已成功初始化
    pub fn initialized(&self) -> bool {
        self.card_type != SD_TYPE_ERR
    }

    /// 标记卡已移除，下次检测时重新初始化
    pub fn invalidate(&mut self) {
        self.card_type = SD_TYPE_ERR;
        self.sector_count = 0;
    }

    /// 运行中检测已初始化卡是否仍插着。
    /// 本板 TF 卡座没有 CD 检测脚，只能通过 SPI 发 CMD13(SEND_STATUS) 看是否有响应。
    pub fn is_card_present(&mut self) -> bool {
        if self.card_type == SD_TYPE_ERR {
            return false;
        }
        self.set_speed(false);
        let r1 = self.send_cmd(CMD13, 0, 0x01);
        if r1 != 0xFF {
            let _ = self.xfer(0xFF); // R2 第二个状态字节
        }
        self.dis_select();
        self.set_speed(true);
        r1 != 0xFF
    }

    /// 读 CID (16 字节)
    pub fn read_cid(&mut self, buf: &mut [u8; 16]) -> bool {
        let r1 = self.send_cmd(CMD10, 0, 0x01);
        let ok = r1 == 0 && self.recv_data(buf);
        self.dis_select();
        ok
    }
}
