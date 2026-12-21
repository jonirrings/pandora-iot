#![allow(dead_code)]

//! TF 卡挂载后的配置/字库/WiFi 固件处理与 QSPI Flash 写入。

use crate::config::NodeConfig;
use crate::fat32::{self, Fat32};
use crate::font_zh;
use crate::sd_card::SdCard;
use crate::state::{FW_BAD, FW_ERROR, FW_FLASHED, FW_NO_FILE, FW_UNKNOWN, FW_UP_TO_DATE, SysInfo};
use crate::w25q128::W25q128;
use crate::wiced;

/// 比较 TF 卡文件 [skip, skip+len) 与 W25Q128 的 wifi_image 分区
/// Ok(true)=完全相同, Ok(false)=有差异, Err=读卡/读 Flash 失败
pub(crate) fn flash_matches_file(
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

/// 把 TF 卡文件 [skip, skip+len) 写入 W25Q128 指定 Flash 分区
pub(crate) fn flash_write_file(
    flash: &mut W25q128,
    fs: &Fat32,
    sd: &mut SdCard,
    file: fat32::FileEntry,
    skip: u32,
    len: u32,
    base: u32,
) -> bool {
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
pub(crate) fn handle_sd_mounted(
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

    // Unicode 16x16 中文字库: SYSTEM/FONT/FONT16_U.BIN -> W25Q128 0x200000 (1MB 分区)
    {
        let font_file = fs.find_path(sd, "SYSTEM/FONT/FONT16_U.BIN");
        match font_file {
            None => {
                defmt::warn!("TF font: SYSTEM/FONT/FONT16_U.BIN not found");
            }
            Some(ff) => {
                let mut hdr = [0u8; 32];
                if fs.read_file_into(sd, ff, &mut hdr) != Some(32)
                    || !font_zh::validate_header(&hdr, ff.size)
                {
                    defmt::warn!("TF font: invalid PFNT header/size={}", ff.size);
                } else {
                    let glyph_count = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
                    let glyph_offset = u32::from_le_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);
                    let total = glyph_offset + glyph_count * 32;
                    let mut fhdr = [0u8; 32];
                    flash.read(font_zh::FONT_FLASH_ADDR, &mut fhdr);
                    if fhdr == hdr {
                        defmt::info!("TF font: W25Q128 @0x200000 already up-to-date");
                    } else {
                        defmt::info!("TF font: flashing {} bytes to W25Q128 @0x200000...", total);
                        if flash_write_file(flash, &fs, sd, ff, 0, total, font_zh::FONT_FLASH_ADDR)
                        {
                            let mut vh = [0u8; 32];
                            flash.read(font_zh::FONT_FLASH_ADDR, &mut vh);
                            if vh == hdr {
                                defmt::info!("TF font: flash verify OK");
                            } else {
                                defmt::error!("TF font: flash verify mismatch");
                            }
                        } else {
                            defmt::error!("TF font: write failed");
                        }
                    }
                }
            }
        }
        defmt::info!("font_zh probe -> ready={}", font_zh::probe());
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
            if !flash_write_file(
                flash,
                &fs,
                sd,
                file,
                96,
                img_size,
                wiced::WIFI_IMG_FLASH_ADDR,
            ) {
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
