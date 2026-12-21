#![allow(dead_code)]

//! USB OTG FS Mass Storage Class (Bulk-Only Transport + SCSI subset)
//! 把板载 TF 卡作为 USB 大容量存储设备暴露给 PC, 由 PC 端文件系统直接读写 TF 卡。
//! 固件只需要提供原始 512 字节扇区读写 (SdCard::read_block / write_block)。

use core::sync::atomic::{AtomicBool, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Timer};
use embassy_usb::control::{InResponse, OutResponse, Recipient, Request, RequestType};
use embassy_usb::driver::{EndpointIn, EndpointOut};
use embassy_usb::{Builder, Handler};

use crate::sd_card::SdCard;

/// USB MSC 已配置/连接标志: 连接期间主循环不进入 STOP2 待机
pub static USB_ACTIVE: AtomicBool = AtomicBool::new(false);

const USB_CLASS_MSC: u8 = 0x08;
const USB_SUBCLASS_SCSI: u8 = 0x06;
const USB_PROTOCOL_BULK_ONLY: u8 = 0x50;
const MSC_REQ_GET_MAX_LUN: u8 = 0xFE;
const MSC_REQ_BULK_ONLY_RESET: u8 = 0xFF;
const BULK_EP_SIZE: u16 = 64;

/// MSC 控制请求处理 (GET_MAX_LUN / Bulk-Only Mass Storage Reset)
pub struct Control;

impl Handler for Control {
    fn configured(&mut self, configured: bool) {
        USB_ACTIVE.store(configured, Ordering::Relaxed);
        defmt::info!("USB MSC: configured={}", configured);
    }

    fn reset(&mut self) {
        USB_ACTIVE.store(false, Ordering::Relaxed);
    }

    fn control_out(&mut self, req: Request, _data: &[u8]) -> Option<OutResponse> {
        if req.request_type == RequestType::Class
            && req.recipient == Recipient::Interface
            && req.index == 0
            && req.request == MSC_REQ_BULK_ONLY_RESET
        {
            Some(OutResponse::Accepted)
        } else {
            None
        }
    }

    fn control_in<'a>(&'a mut self, req: Request, buf: &'a mut [u8]) -> Option<InResponse<'a>> {
        if req.request_type == RequestType::Class
            && req.recipient == Recipient::Interface
            && req.index == 0
        {
            match req.request {
                MSC_REQ_GET_MAX_LUN => {
                    if buf.is_empty() {
                        Some(InResponse::Rejected)
                    } else {
                        buf[0] = 0; // 只有 LUN 0 (= TF 卡)
                        Some(InResponse::Accepted(&buf[..1]))
                    }
                }
                _ => Some(InResponse::Rejected),
            }
        } else {
            None
        }
    }
}

/// 在 UsbDevice builder 中添加 MSC 接口, 返回 Bulk OUT / Bulk IN 端点。
/// 注意: 本设备只有一个接口, 接口号固定为 0。
pub fn new_class<'d, D: embassy_usb::driver::Driver<'d>>(
    builder: &mut Builder<'d, D>,
    control: &'d mut Control,
) -> (D::EndpointOut, D::EndpointIn) {
    let mut func = builder.function(USB_CLASS_MSC, USB_SUBCLASS_SCSI, USB_PROTOCOL_BULK_ONLY);
    let mut iface = func.interface();
    let mut alt = iface.alt_setting(
        USB_CLASS_MSC,
        USB_SUBCLASS_SCSI,
        USB_PROTOCOL_BULK_ONLY,
        None,
    );
    let ep_out = alt.endpoint_bulk_out(None, BULK_EP_SIZE);
    let ep_in = alt.endpoint_bulk_in(None, BULK_EP_SIZE);
    drop(func);
    builder.handler(control);
    (ep_out, ep_in)
}

#[derive(Default)]
struct Sense {
    key: u8,
    asc: u8,
    ascq: u8,
}

impl Sense {
    fn set_not_ready(&mut self) {
        self.key = 0x02;
        self.asc = 0x3A;
        self.ascq = 0x00;
    }
    fn set_invalid_op(&mut self) {
        self.key = 0x05;
        self.asc = 0x20;
        self.ascq = 0x00;
    }
    fn set_medium_error(&mut self) {
        self.key = 0x03;
        self.asc = 0x11;
        self.ascq = 0x00;
    }
    fn clear(&mut self) {
        self.key = 0;
        self.asc = 0;
        self.ascq = 0;
    }
    fn build(&self, out: &mut [u8; 18]) {
        *out = [0u8; 18];
        out[0] = 0x70; // current error, fixed format
        out[2] = self.key;
        out[7] = 0x0A; // additional sense length
        out[12] = self.asc;
        out[13] = self.ascq;
    }
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

/// 批量 Bulk IN 传输每次最多 256B（4 个 64B 包）；实测一次写满 512B FIFO
/// 在 OTG FS 上会导致传输不完成，因此留一半 FIFO 余量。
const BULK_IN_CHUNK: usize = 256;

async fn send_data<I: EndpointIn>(ep_in: &mut I, data: &[u8]) {
    crate::wwdg_pet();
    for chunk in data.chunks(BULK_IN_CHUNK) {
        if ep_in.write(chunk).await.is_err() {
            break;
        }
    }
}

async fn write_sector_in<I: EndpointIn>(ep_in: &mut I, data: &[u8]) -> bool {
    for chunk in data.chunks(BULK_IN_CHUNK) {
        crate::wwdg_pet();
        if ep_in.write(chunk).await.is_err() {
            return false;
        }
    }
    true
}

async fn consume_out<O: EndpointOut>(ep_out: &mut O, mut rem: u32) {
    let mut pkt = [0u8; BULK_EP_SIZE as usize];
    while rem > 0 {
        crate::wwdg_pet();
        match ep_out.read(&mut pkt).await {
            Ok(0) => break,
            Ok(n) => {
                rem = rem.saturating_sub(n as u32);
            }
            Err(_) => break,
        }
    }
}

async fn read_out_exact<O: EndpointOut>(ep_out: &mut O, buf: &mut [u8]) -> bool {
    let mut got = 0usize;
    let mut pkt = [0u8; BULK_EP_SIZE as usize];
    while got < buf.len() {
        crate::wwdg_pet();
        match ep_out.read(&mut pkt).await {
            Ok(0) => return false,
            Ok(n) => {
                let take = (buf.len() - got).min(n);
                buf[got..got + take].copy_from_slice(&pkt[..take]);
                got += take;
                if take < n {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    true
}

async fn card_ready(sd: &'static Mutex<CriticalSectionRawMutex, SdCard>) -> bool {
    // USB 活跃期间主循环不轮询热插拔; 这里直接检查初始化状态, 避免 CMD13 切 400kHz 拖慢传输
    let g = sd.lock().await;
    g.initialized() && g.sector_count > 0
}

/// USB MSC 主任务: 循环处理 CBW -> 数据阶段 -> CSW
pub async fn run<O: EndpointOut, I: EndpointIn>(
    ep_out: &mut O,
    ep_in: &mut I,
    sd: &'static Mutex<CriticalSectionRawMutex, SdCard>,
) {
    let mut sense = Sense::default();
    let mut pkt = [0u8; BULK_EP_SIZE as usize];
    let mut resp = [0u8; 64];

    loop {
        crate::wwdg_pet();
        // 等待主机配置端点; 断开/复位后在这里休眠, 不忙等
        ep_out.wait_enabled().await;
        let n = match ep_out.read(&mut pkt).await {
            Ok(n) => n,
            Err(_) => {
                Timer::after(Duration::from_millis(10)).await;
                continue;
            }
        };
        if n < 31 || &pkt[0..4] != b"USBC" {
            // 无效 CBW, 丢弃
            continue;
        }
        let tag = u32::from_le_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
        let data_len = u32::from_le_bytes([pkt[8], pkt[9], pkt[10], pkt[11]]);
        let dir_in = (pkt[12] & 0x80) != 0;
        let cb_len = (pkt[14] as usize).min(16);
        let cdb = &pkt[15..15 + cb_len];
        let op = cdb.first().copied().unwrap_or(0);

        let mut status: u8 = 0; // 0=passed 1=failed
        let mut residue = data_len;
        let mut handled_io = false;
        let mut resp_len = 0usize;

        match op {
            // TEST UNIT READY
            0x00 => {
                if !card_ready(sd).await {
                    sense.set_not_ready();
                    status = 1;
                }
            }
            // REQUEST SENSE
            0x03 => {
                let mut s = [0u8; 18];
                sense.build(&mut s);
                sense.clear();
                resp[..18].copy_from_slice(&s);
                resp_len = 18;
            }
            // INQUIRY
            0x12 => {
                let vpd = cdb.get(1).copied().unwrap_or(0) & 1;
                if vpd != 0 {
                    // 只支持标准 INQUIRY; VPD 返回不支持
                    sense.set_invalid_op();
                    status = 1;
                } else {
                    resp[..36].fill(0);
                    resp[0] = 0x00; // direct access block device
                    resp[1] = 0x80; // removable
                    resp[2] = 0x06; // SPC-3
                    resp[3] = 0x02;
                    resp[4] = 31; // additional length
                    resp[7] = 0x02;
                    resp[8..16].copy_from_slice(b"Pandora ");
                    resp[16..32].copy_from_slice(b"TF Card MSC     ");
                    resp[32..36].copy_from_slice(b"1.00");
                    resp_len = 36;
                }
            }
            // READ FORMAT CAPACITIES
            0x23 => {
                let g = sd.lock().await;
                if g.initialized() && g.sector_count > 0 {
                    let sectors = g.sector_count;
                    resp[..12].fill(0);
                    resp[0..4].copy_from_slice(&8u32.to_be_bytes());
                    resp[4..8].copy_from_slice(&sectors.to_be_bytes());
                    resp[8] = 0x02; // formatted media
                    resp[9..12].copy_from_slice(&[0x00, 0x02, 0x00]); // block length 512
                    resp_len = 12;
                } else {
                    sense.set_not_ready();
                    status = 1;
                }
            }
            // READ CAPACITY (10)
            0x25 => {
                let g = sd.lock().await;
                if g.initialized() && g.sector_count > 0 {
                    let last = g.sector_count.saturating_sub(1);
                    resp[0..4].copy_from_slice(&last.to_be_bytes());
                    resp[4..8].copy_from_slice(&512u32.to_be_bytes());
                    resp_len = 8;
                } else {
                    sense.set_not_ready();
                    status = 1;
                }
            }
            // READ (10)
            0x28 if cdb.len() >= 10 => {
                let lba = be32(&cdb[2..6]);
                let blocks = be16(&cdb[7..9]) as u32;
                let want = blocks.min(data_len / 512);
                let mut sent = 0u32;
                let mut g = sd.lock().await;
                if !g.initialized() {
                    sense.set_not_ready();
                    status = 1;
                } else if want == 1 {
                    let mut sec = [0u8; 512];
                    crate::wwdg_pet();
                    if g.read_block(lba, &mut sec) && write_sector_in(ep_in, &sec).await {
                        sent = 512;
                    } else {
                        sense.set_medium_error();
                        status = 1;
                    }
                } else if want > 1 {
                    // 一次 CMD18 连续读出整个请求，分块经批量 Bulk IN 发给主机
                    if !g.begin_read_blocks(lba) {
                        sense.set_medium_error();
                        status = 1;
                    } else {
                        for _ in 0..want {
                            let mut sec = [0u8; 512];
                            crate::wwdg_pet();
                            if !g.read_next_block(&mut sec) {
                                sense.set_medium_error();
                                status = 1;
                                break;
                            }
                            if !write_sector_in(ep_in, &sec).await {
                                status = 1;
                                break;
                            }
                            sent += 512;
                            crate::wwdg_pet();
                        }
                        g.end_read_blocks();
                    }
                }
                drop(g);
                residue = data_len.saturating_sub(sent);
                handled_io = true;
            }
            // WRITE (10)
            0x2A if cdb.len() >= 10 => {
                let lba = be32(&cdb[2..6]);
                let blocks = be16(&cdb[7..9]) as u32;
                let want = blocks.min(data_len / 512);
                let mut consumed = 0u32;
                let mut failed = false;
                let mut g = sd.lock().await;
                let multi = want > 1;
                let mut card_ok = g.initialized();
                if !card_ok {
                    sense.set_not_ready();
                    status = 1;
                    failed = true;
                } else if multi {
                    // 一次 CMD25 连续写入，减少每扇区命令/片选开销
                    if !g.begin_write_blocks(lba, want) {
                        sense.set_medium_error();
                        status = 1;
                        failed = true;
                        card_ok = false;
                    }
                }
                for i in 0..want {
                    let mut sec = [0u8; 512];
                    if !read_out_exact(ep_out, &mut sec).await {
                        status = 1;
                        failed = true;
                        break;
                    }
                    consumed += 512;
                    crate::wwdg_pet();
                    if card_ok && !failed {
                        let ok = if multi {
                            g.write_next_block(&sec)
                        } else {
                            g.write_block(lba.wrapping_add(i), &sec)
                        };
                        if !ok {
                            sense.set_medium_error();
                            status = 1;
                            failed = true;
                        }
                    }
                    crate::wwdg_pet();
                }
                if card_ok && multi {
                    if !g.end_write_blocks(!failed) && !failed {
                        sense.set_medium_error();
                        status = 1;
                    }
                }
                drop(g);
                // 消费剩余/未处理的数据阶段, 保持 BOT 同步
                if consumed < data_len {
                    consume_out(ep_out, data_len - consumed).await;
                }
                residue = 0;
                handled_io = true;
            }
            // MODE SENSE (6)
            0x1A => {
                resp[..4].copy_from_slice(&[0x03, 0x00, 0x00, 0x00]);
                resp_len = 4;
            }
            // MODE SENSE (10)
            0x5A => {
                resp[..8].fill(0);
                resp[1] = 0x06; // mode data length = 6
                resp_len = 8;
            }
            // MODE SELECT (6/10): 接收并忽略参数数据
            0x15 | 0x55 => {
                if !dir_in && data_len > 0 {
                    consume_out(ep_out, data_len).await;
                }
                handled_io = true;
                residue = 0;
            }
            // SYNCHRONIZE CACHE / START STOP UNIT / PREVENT ALLOW / SEND DIAGNOSTIC
            0x35 | 0x1B | 0x1E | 0x1D => {}
            // VERIFY (10)
            0x2F => {
                if !dir_in && data_len > 0 {
                    consume_out(ep_out, data_len).await;
                }
                handled_io = true;
                residue = 0;
            }
            _ => {
                sense.set_invalid_op();
                status = 1;
                if !dir_in && data_len > 0 {
                    consume_out(ep_out, data_len).await;
                    handled_io = true;
                    residue = 0;
                }
            }
        }

        if !handled_io {
            if dir_in {
                let mut send_len = resp_len.min(data_len as usize);
                // 失败的小数据 IN 命令补齐 0, 避免主机等待数据阶段超时
                if status != 0 && send_len == 0 && data_len > 0 && data_len as usize <= resp.len() {
                    resp[..data_len as usize].fill(0);
                    send_len = data_len as usize;
                }
                if send_len > 0 {
                    send_data(ep_in, &resp[..send_len]).await;
                }
                residue = data_len.saturating_sub(send_len as u32);
            } else if data_len > 0 {
                consume_out(ep_out, data_len).await;
                residue = 0;
            } else {
                residue = 0;
            }
        }

        // 发送 CSW (13 bytes)
        let mut csw = [0u8; 13];
        csw[0..4].copy_from_slice(b"USBS");
        csw[4..8].copy_from_slice(&tag.to_le_bytes());
        csw[8..12].copy_from_slice(&residue.to_le_bytes());
        csw[12] = status;
        if ep_in.write(&csw).await.is_err() {
            Timer::after(Duration::from_millis(10)).await;
        }
    }
}
