#![allow(dead_code)]

//! 最小 FAT32 只读驱动 (供 TF 卡加载 pandora.cfg / wifi_image_1.0.rbl)
//! 只支持 MBR 单分区 + FAT32、512 字节扇区、根目录、8.3 短文件名和 VFAT 长文件名。

use alloc::vec::Vec;

use crate::sd_card::SdCard;

#[derive(Clone, Copy)]
pub struct Fat32 {
    pub part_lba: u32,
    pub fat_lba: u32,
    pub data_lba: u32,
    pub sectors_per_cluster: u32,
    pub root_cluster: u32,
}

#[derive(Clone, Copy)]
pub struct FileEntry {
    pub cluster: u32,
    pub size: u32,
    pub attr: u8,
}

fn rd16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn rd32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn lower(b: u8) -> u8 {
    if b.is_ascii_uppercase() { b + 32 } else { b }
}

fn short_name_matches(raw: &[u8], target_lower: &str) -> bool {
    let mut name = [0u8; 8];
    let mut name_len = 8;
    while name_len > 0 && raw[name_len - 1] == b' ' {
        name_len -= 1;
    }
    for i in 0..name_len {
        name[i] = lower(raw[i]);
    }
    let mut ext = [0u8; 3];
    let mut ext_len = 3;
    while ext_len > 0 && raw[8 + ext_len - 1] == b' ' {
        ext_len -= 1;
    }
    for i in 0..ext_len {
        ext[i] = lower(raw[8 + i]);
    }
    let mut out = [0u8; 12];
    let total = name_len + if ext_len > 0 { 1 + ext_len } else { 0 };
    if total > out.len() {
        return false;
    }
    if name_len > 8 || ext_len > 3 || total > out.len() {
        return false;
    }
    out[..name_len].copy_from_slice(&name[..name_len]);
    let mut pos = name_len;
    if ext_len > 0 {
        out[pos] = b'.';
        pos += 1;
        out[pos..pos + ext_len].copy_from_slice(&ext[..ext_len]);
        pos += ext_len;
    }
    pos == target_lower.len() && &out[..pos] == target_lower.as_bytes()
}

impl Fat32 {
    /// 挂载 TF 卡上的 FAT32 分区。失败返回 None (非 FAT32 / 读卡错误)
    pub fn mount(sd: &mut SdCard) -> Option<Self> {
        let mut mbr = [0u8; 512];
        if !sd.read_block(0, &mut mbr) {
            return None;
        }
        if mbr[510] != 0x55 || mbr[511] != 0xAA {
            return None;
        }

        // 先按 MBR 分区表找 FAT32 分区，失败再按 superfloppy (LBA 0 直接是 BPB) 尝试
        let mut part_lba: Option<u32> = None;
        for i in 0..4 {
            let off = 446 + i * 16;
            let ptype = mbr[off + 4];
            let lba = rd32(&mbr, off + 8);
            let count = rd32(&mbr, off + 12);
            if lba == 0 || count == 0 {
                continue;
            }
            if matches!(ptype, 0x0B | 0x0C | 0x0E) {
                part_lba = Some(lba);
                break;
            }
            if part_lba.is_none() && ptype != 0 {
                part_lba = Some(lba);
            }
        }

        let mut candidates = [u32::MAX; 2];
        let mut nc = 0;
        if let Some(lba) = part_lba {
            candidates[nc] = lba;
            nc += 1;
        }
        if !candidates[..nc].contains(&0) {
            candidates[nc] = 0;
            nc += 1;
        }
        for &lba in &candidates[..nc] {
            if let Some(fs) = Self::parse_bpb(sd, lba) {
                return Some(fs);
            }
        }
        None
    }

    fn parse_bpb(sd: &mut SdCard, part_lba: u32) -> Option<Self> {
        let mut b = [0u8; 512];
        if !sd.read_block(part_lba, &mut b) {
            return None;
        }
        if b[510] != 0x55 || b[511] != 0xAA {
            return None;
        }
        let bps = rd16(&b, 11) as u32;
        let spc = b[13] as u32;
        let reserved = rd16(&b, 14) as u32;
        let num_fats = b[16] as u32;
        let root_ent = rd16(&b, 17) as u32;
        let fat_sz16 = rd16(&b, 22) as u32;
        let fat_sz32 = rd32(&b, 36);
        let root_cluster = rd32(&b, 44);

        let fs_tag = &b[3..11];
        if fs_tag == b"NTFS    " || fs_tag == b"EXFAT   " {
            defmt::warn!(
                "TF filesystem is NTFS/exFAT, please format as FAT32 (fs={=[u8]:#x})",
                fs_tag
            );
            return None;
        }
        if bps != 512
            || spc == 0
            || !spc.is_power_of_two()
            || reserved == 0
            || num_fats == 0
            || root_ent != 0
            || fat_sz16 != 0
            || fat_sz32 == 0
            || root_cluster < 2
        {
            return None;
        }
        let fat_lba = part_lba.checked_add(reserved)?;
        let data_lba = fat_lba.checked_add(fat_sz32.checked_mul(num_fats)?)?;
        Some(Fat32 {
            part_lba,
            fat_lba,
            data_lba,
            sectors_per_cluster: spc,
            root_cluster,
        })
    }

    fn cluster_lba(&self, cluster: u32) -> u32 {
        self.data_lba + (cluster - 2) * self.sectors_per_cluster
    }

    fn fat_next(&self, sd: &mut SdCard, cluster: u32) -> Option<u32> {
        let fat_off = cluster.checked_mul(4)?;
        let sec = self.fat_lba + fat_off / 512;
        let idx = ((fat_off % 512) / 4) as usize;
        let mut b = [0u8; 512];
        if !sd.read_block(sec, &mut b) {
            return None;
        }
        let raw = rd32(&b, idx * 4) & 0x0FFF_FFFF;
        if raw >= 0x0FFF_FFF8 {
            None // end of chain
        } else if raw >= 2 {
            Some(raw)
        } else {
            None // invalid cluster
        }
    }

    fn short_or_lfn_matches(
        raw_short: &[u8],
        lfn: &[u16; 64],
        lfn_len: usize,
        target_lower: &str,
    ) -> bool {
        if short_name_matches(raw_short, target_lower) {
            return true;
        }
        if lfn_len == 0 || lfn_len > 64 {
            return false;
        }
        let tb = target_lower.as_bytes();
        let mut ti = 0usize;
        for slot in 0..5 {
            for j in 0..13 {
                let idx = slot * 13 + j;
                if idx >= lfn_len || idx >= 64 {
                    return ti == tb.len();
                }
                let c = lfn[idx];
                if c == 0x0000 || c == 0xFFFF {
                    return ti == tb.len();
                }
                if c > 0x7F || ti >= tb.len() || lower(c as u8) != tb[ti] {
                    return false;
                }
                ti += 1;
            }
        }
        ti == tb.len()
    }

    fn read_lfn_chars(entry: &[u8], slot: usize, lfn: &mut [u16; 64]) {
        let pos = slot * 13;
        let mut vals = [0xFFFFu16; 13];
        for i in 0..5 {
            vals[i] = rd16(entry, 1 + i * 2);
        }
        for i in 0..6 {
            vals[5 + i] = rd16(entry, 14 + i * 2);
        }
        for i in 0..2 {
            vals[11 + i] = rd16(entry, 28 + i * 2);
        }
        for i in 0..13 {
            if pos + i < 64 {
                lfn[pos + i] = vals[i];
            }
        }
    }

    /// 在指定目录簇内按文件名查找 (不区分大小写，支持 VFAT 长文件名)
    fn find_entry_in_dir(
        &self,
        sd: &mut SdCard,
        start_cluster: u32,
        target_lower: &str,
    ) -> Option<FileEntry> {
        let mut dir_cluster = start_cluster;
        let mut lfn = [0xFFFFu16; 64];
        let mut lfn_len = 0usize;
        let mut lfn_active = false;
        let mut clusters = 0u32;

        while dir_cluster >= 2 && clusters < 65536 {
            clusters += 1;
            let base = self.cluster_lba(dir_cluster);
            for sec_i in 0..self.sectors_per_cluster {
                let mut sec = [0u8; 512];
                if !sd.read_block(base + sec_i, &mut sec) {
                    return None;
                }
                for e in 0..16 {
                    let entry = &sec[e * 32..(e + 1) * 32];
                    let first = entry[0];
                    if first == 0x00 {
                        return None;
                    }
                    if first == 0xE5 {
                        lfn_active = false;
                        lfn_len = 0;
                        continue;
                    }
                    let attr = entry[11];
                    if attr == 0x0F {
                        let ord = entry[0] & 0x1F;
                        if ord == 0 || ord > 20 {
                            lfn_active = false;
                            continue;
                        }
                        let slot = (ord - 1) as usize;
                        if entry[0] & 0x40 != 0 {
                            lfn = [0xFFFFu16; 64];
                            lfn_active = slot < 5;
                            lfn_len = 0;
                        }
                        if lfn_active {
                            if slot < 5 {
                                Self::read_lfn_chars(entry, slot, &mut lfn);
                                let end = (slot + 1) * 13;
                                if end > lfn_len {
                                    lfn_len = end.min(64);
                                }
                            } else {
                                lfn_active = false;
                                lfn_len = 0;
                            }
                        }
                        continue;
                    }
                    if attr & 0x08 != 0 {
                        // 卷标
                        lfn_active = false;
                        lfn_len = 0;
                        continue;
                    }
                    let matched = Self::short_or_lfn_matches(
                        &entry[0..11],
                        &lfn,
                        if lfn_active { lfn_len } else { 0 },
                        target_lower,
                    );
                    lfn_active = false;
                    lfn_len = 0;
                    if matched {
                        let hi = rd16(entry, 20) as u32;
                        let lo = rd16(entry, 26) as u32;
                        return Some(FileEntry {
                            cluster: (hi << 16) | lo,
                            size: rd32(entry, 28),
                            attr,
                        });
                    }
                }
            }
            match self.fat_next(sd, dir_cluster) {
                Some(next) => dir_cluster = next,
                None => break,
            }
        }
        None
    }

    /// 在根目录按文件名查找 (不区分大小写，支持 VFAT 长文件名)
    pub fn find_file(&self, sd: &mut SdCard, target_lower: &str) -> Option<FileEntry> {
        self.find_entry_in_dir(sd, self.root_cluster, target_lower)
    }

    /// 按路径查找文件，例如 "PICTURE/PANDORA.BMP"；目录/文件名不区分大小写
    pub fn find_path(&self, sd: &mut SdCard, path: &str) -> Option<FileEntry> {
        let mut cluster = self.root_cluster;
        let mut parts = path.split('/').filter(|p| !p.is_empty()).peekable();
        let mut found: Option<FileEntry> = None;
        while let Some(part) = parts.next() {
            if part.len() > 63 {
                return None;
            }
            let mut lower = [0u8; 64];
            for (i, &b) in part.as_bytes().iter().enumerate() {
                lower[i] = if b.is_ascii_uppercase() { b + 32 } else { b };
            }
            let lower_str = core::str::from_utf8(&lower[..part.len()]).ok()?;
            let entry = self.find_entry_in_dir(sd, cluster, lower_str)?;
            if parts.peek().is_some() {
                if entry.attr & 0x10 == 0 || entry.cluster < 2 {
                    return None;
                }
                cluster = entry.cluster;
            } else {
                if entry.attr & 0x10 != 0 {
                    return None;
                }
                found = Some(entry);
            }
        }
        found
    }

    /// 读取文件开头最多 buf.len() 字节；返回实际读到的字节数
    pub fn read_file_into(
        &self,
        sd: &mut SdCard,
        file: FileEntry,
        buf: &mut [u8],
    ) -> Option<usize> {
        let want = (file.size as usize).min(buf.len());
        if want == 0 {
            return Some(0);
        }
        if file.cluster < 2 {
            return None;
        }
        let mut filled = 0usize;
        let mut cluster = file.cluster;
        let mut guard = 0u32;
        while filled < want && guard < 65536 {
            guard += 1;
            let base = self.cluster_lba(cluster);
            for sec_i in 0..self.sectors_per_cluster {
                if filled >= want {
                    break;
                }
                let mut sec = [0u8; 512];
                if !sd.read_block(base + sec_i, &mut sec) {
                    return None;
                }
                crate::wwdg_pet();
                let n = (want - filled).min(512);
                buf[filled..filled + n].copy_from_slice(&sec[..n]);
                filled += n;
            }
            if filled >= want {
                break;
            }
            match self.fat_next(sd, cluster) {
                Some(next) => cluster = next,
                None => return None,
            }
        }
        Some(filled)
    }

    /// 将整个文件读入 Vec（限制最大长度，供 JPEG 解码等整文件读取场景使用）
    pub fn read_file_to_vec(
        &self,
        sd: &mut SdCard,
        file: FileEntry,
        max_len: u32,
    ) -> Option<Vec<u8>> {
        if file.size > max_len {
            return None;
        }
        let mut out = Vec::new();
        out.try_reserve_exact(file.size as usize).ok()?;
        let ok = self.stream_file(sd, file, 0, |chunk| {
            out.extend_from_slice(chunk);
            true
        });
        if ok && out.len() == file.size as usize {
            Some(out)
        } else {
            None
        }
    }

    /// 流式读取文件 [skip, file.size) 范围，按扇区回调；回调返回 false 表示中止
    pub fn stream_file<F: FnMut(&[u8]) -> bool>(
        &self,
        sd: &mut SdCard,
        file: FileEntry,
        skip: u32,
        mut cb: F,
    ) -> bool {
        if file.size == 0 || skip >= file.size {
            return true;
        }
        if file.cluster < 2 {
            return false;
        }
        let mut cluster = file.cluster;
        let mut pos = 0u32;
        let mut guard = 0u32;
        while pos < file.size && guard < 65536 {
            guard += 1;
            let base = self.cluster_lba(cluster);
            for sec_i in 0..self.sectors_per_cluster {
                if pos >= file.size {
                    break;
                }
                let mut sec = [0u8; 512];
                if !sd.read_block(base + sec_i, &mut sec) {
                    return false;
                }
                crate::wwdg_pet();
                let chunk_len = (file.size - pos).min(512) as usize;
                let sec_end = pos.saturating_add(chunk_len as u32);
                if sec_end > skip {
                    let from = if pos < skip { (skip - pos) as usize } else { 0 };
                    if !cb(&sec[from..chunk_len]) {
                        return false;
                    }
                }
                pos = pos.saturating_add(512);
            }
            if pos >= file.size {
                break;
            }
            match self.fat_next(sd, cluster) {
                Some(next) => cluster = next,
                None => return false,
            }
        }
        pos >= file.size
    }
}
