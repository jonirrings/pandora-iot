#![allow(dead_code)]

//! 最小 FAT32 驱动 (读取配置/RBL/字库/图片/音频，并支持录音文件创建与顺序写入)
//! 支持 MBR 单分区 + FAT32、512 字节扇区、目录路径查找、8.3 短文件名和 VFAT 长文件名读取。

use alloc::vec::Vec;

use crate::sd_card::SdCard;

#[derive(Clone, Copy)]
pub struct Fat32 {
    pub part_lba: u32,
    pub fat_lba: u32,
    pub data_lba: u32,
    pub sectors_per_cluster: u32,
    pub root_cluster: u32,
    pub num_fats: u32,
    pub fat_sectors: u32,
    pub fsinfo_lba: Option<u32>,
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
        let fsinfo_sec = rd16(&b, 48) as u32;
        let fsinfo_lba = if fsinfo_sec != 0 && fsinfo_sec != 0xFFFF {
            part_lba.checked_add(fsinfo_sec)
        } else {
            None
        };
        Some(Fat32 {
            part_lba,
            fat_lba,
            data_lba,
            sectors_per_cluster: spc,
            root_cluster,
            num_fats,
            fat_sectors: fat_sz32,
            fsinfo_lba,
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

    /// 按路径查找任意目录/文件条目，例如 "PICTURE/PANDORA.BMP" 或 "AUDIO"；
    /// 目录/文件名不区分大小写，支持 VFAT 长文件名
    pub fn find_path_any(&self, sd: &mut SdCard, path: &str) -> Option<FileEntry> {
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
                found = Some(entry);
            }
        }
        found
    }

    /// 按路径查找文件 (不返回目录)
    pub fn find_path(&self, sd: &mut SdCard, path: &str) -> Option<FileEntry> {
        let e = self.find_path_any(sd, path)?;
        if e.attr & 0x10 != 0 {
            None
        } else {
            Some(e)
        }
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


// ---------------------------------------------------------------------------
// FAT32 写入支持 (录音 WAV 保存): 新建 8.3 文件、分配簇、顺序写扇区、更新目录项
// ---------------------------------------------------------------------------
const FAT_EOC: u32 = 0x0FFF_FFFF;
const FAT_MASK: u32 = 0x0FFF_FFFF;

#[derive(Clone, Copy)]
pub struct DirSlot {
    pub sector: u32,
    pub offset: u16,
}

#[derive(Clone, Copy)]
pub struct WavInfo {
    pub channels: u8,
    pub data_offset: u32,
    pub data_size: u32,
    pub frame_bytes: u8,
}

fn wr16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn wr32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

/// 顺序文件读取游标 (支持从任意文件偏移开始，按字节流读取)
pub struct FileCursor {
    pub fs: Fat32,
    pub file: FileEntry,
    cluster: u32,
    sector_in_cluster: u32,
    byte_in_sector: u16,
    pos: u32,
    limit: u32,
    sec: [u8; 512],
    sec_valid: bool,
    valid: bool,
}

impl FileCursor {
    pub fn new(
        fs: &Fat32,
        sd: &mut SdCard,
        file: FileEntry,
        start: u32,
        len: u32,
    ) -> Option<Self> {
        if start > file.size || file.cluster < 2 {
            return None;
        }
        let limit = start.saturating_add(len).min(file.size);
        let cluster_bytes = fs.sectors_per_cluster * 512;
        let start_cluster_idx = start / cluster_bytes;
        let mut cluster = file.cluster;
        for _ in 0..start_cluster_idx {
            cluster = fs.fat_next(sd, cluster)?;
        }
        let off_in_cluster = start % cluster_bytes;
        Some(Self {
            fs: *fs,
            file,
            cluster,
            sector_in_cluster: off_in_cluster / 512,
            byte_in_sector: (off_in_cluster % 512) as u16,
            pos: start,
            limit,
            sec: [0u8; 512],
            sec_valid: false,
            valid: true,
        })
    }

    pub fn remaining(&self) -> u32 {
        self.limit.saturating_sub(self.pos)
    }

    /// 顺序读取最多 out.len() 字节；返回实际读取字节数 (0 表示结束/错误)
    pub fn read(&mut self, sd: &mut SdCard, out: &mut [u8]) -> usize {
        if !self.valid {
            return 0;
        }
        let mut written = 0usize;
        while written < out.len() && self.pos < self.limit {
            if !self.sec_valid {
                let lba = self
                    .fs
                    .cluster_lba(self.cluster)
                    .wrapping_add(self.sector_in_cluster);
                if !sd.read_block(lba, &mut self.sec) {
                    self.valid = false;
                    break;
                }
                crate::wwdg_pet();
                self.sec_valid = true;
            }
            let boff = self.byte_in_sector as usize;
            let remain_file = (self.limit - self.pos) as usize;
            let n = (512 - boff).min(out.len() - written).min(remain_file);
            out[written..written + n].copy_from_slice(&self.sec[boff..boff + n]);
            written += n;
            self.pos += n as u32;
            self.byte_in_sector += n as u16;
            if self.byte_in_sector as usize >= 512 {
                self.byte_in_sector = 0;
                self.sec_valid = false;
                self.sector_in_cluster += 1;
                if self.sector_in_cluster >= self.fs.sectors_per_cluster {
                    self.sector_in_cluster = 0;
                    if self.pos < self.limit {
                        match self.fs.fat_next(sd, self.cluster) {
                            Some(next) => self.cluster = next,
                            None => {
                                self.valid = false;
                                break;
                            }
                        }
                    }
                }
            }
        }
        written
    }
}

/// 创建并顺序写入一个 8.3 文件名到指定目录
pub struct FatFileWriter {
    fs: Fat32,
    dir_cluster: u32,
    dir_slot: DirSlot,
    first_cluster: u32,
    last_cluster: u32,
    sector_in_cluster: u32,
    alloc_hint: u32,
    buf: [u8; 512],
    buf_len: usize,
    pub file_size: u32,
}

impl FatFileWriter {
    /// 确保目录存在 (仅支持根目录下的一级目录，如 "AUDIO")
    pub fn ensure_dir(sd: &mut SdCard, name83: &[u8; 11]) -> Option<u32> {
        let fs = Fat32::mount(sd)?;
        let name = core::str::from_utf8(&name83[0..8]).ok()?.trim_end();
        let cluster = name.as_bytes();
        let mut lower = [0u8; 8];
        for (i, &b) in cluster.iter().enumerate() {
            lower[i] = if b.is_ascii_uppercase() { b + 32 } else { b };
        }
        let s = core::str::from_utf8(&lower[..cluster.len()]).ok()?;
        if let Some(e) = fs.find_entry_in_dir(sd, fs.root_cluster, s) {
            if e.attr & 0x10 != 0 && e.cluster >= 2 {
                return Some(e.cluster);
            }
            return None;
        }
        // 创建目录: 分配一个全零簇
        let mut hint = 2u32;
        let new_cluster = fs.alloc_cluster(sd, &mut hint)?;
        let zero = [0u8; 512];
        for s in 0..fs.sectors_per_cluster {
            if !sd.write_block(fs.cluster_lba(new_cluster) + s, &zero) {
                return None;
            }
            crate::wwdg_pet();
        }
        let slot = fs.create_dir_entry(sd, fs.root_cluster, name83, 0x10, new_cluster, 0)?;
        let _ = slot;
        Some(new_cluster)
    }

    /// 在目录 dir_cluster 中新建文件 (8.3 名称，name83 为大写 8+3 原始格式)
    pub fn create(
        fs: &Fat32,
        sd: &mut SdCard,
        dir_cluster: u32,
        name83: &[u8; 11],
        alloc_hint: u32,
    ) -> Option<Self> {
        // 目录中已存在同名文件则失败
        let mut scan_cluster = dir_cluster;
        let mut guard = 0u32;
        while scan_cluster >= 2 && guard < 65536 {
            guard += 1;
            let base = fs.cluster_lba(scan_cluster);
            for sec_i in 0..fs.sectors_per_cluster {
                let mut sec = [0u8; 512];
                if !sd.read_block(base + sec_i, &mut sec) {
                    return None;
                }
                for e in 0..16 {
                    let entry = &sec[e * 32..(e + 1) * 32];
                    if entry[0] == 0x00 {
                        break;
                    }
                    if entry[0] == 0xE5 || entry[11] == 0x0F {
                        continue;
                    }
                    if &entry[0..11] == name83 {
                        return None;
                    }
                }
            }
            match fs.fat_next(sd, scan_cluster) {
                Some(next) => scan_cluster = next,
                None => break,
            }
        }
        let dir_slot = fs.create_dir_entry(sd, dir_cluster, name83, 0x20, 0, 0)?;
        Some(Self {
            fs: *fs,
            dir_cluster,
            dir_slot,
            first_cluster: 0,
            last_cluster: 0,
            sector_in_cluster: 0,
            alloc_hint: alloc_hint.max(2),
            buf: [0u8; 512],
            buf_len: 0,
            file_size: 0,
        })
    }

    /// 预先分配第一个簇 (避免录音开始后第一次写入时因 FAT 扫描/更新导致 DMA 溢出)
    pub fn preallocate_first(&mut self, sd: &mut SdCard) -> bool {
        if self.first_cluster != 0 {
            return true;
        }
        let Some(c) = self.fs.alloc_cluster(sd, &mut self.alloc_hint) else {
            return false;
        };
        self.first_cluster = c;
        self.last_cluster = c;
        self.sector_in_cluster = 0;
        true
    }

    fn flush_sector(&mut self, sd: &mut SdCard) -> bool {
        let spc = self.fs.sectors_per_cluster;
        if self.first_cluster == 0 {
            let Some(c) = self.fs.alloc_cluster(sd, &mut self.alloc_hint) else {
                return false;
            };
            self.first_cluster = c;
            self.last_cluster = c;
            self.sector_in_cluster = 0;
        } else if self.sector_in_cluster >= spc {
            let Some(c) = self.fs.alloc_cluster(sd, &mut self.alloc_hint) else {
                return false;
            };
            if !self.fs.fat_set(sd, self.last_cluster, c) {
                return false;
            }
            self.last_cluster = c;
            self.sector_in_cluster = 0;
        }
        let lba = self
            .fs
            .cluster_lba(self.last_cluster)
            .wrapping_add(self.sector_in_cluster);
        let ok = sd.write_block(lba, &self.buf);
        crate::wwdg_pet();
        if ok {
            self.sector_in_cluster += 1;
            self.buf_len = 0;
        }
        ok
    }

    /// 顺序写入数据并自动按 512 字节扇区刷写
    pub fn write(&mut self, sd: &mut SdCard, mut data: &[u8]) -> bool {
        while !data.is_empty() {
            let n = (512 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + n].copy_from_slice(&data[..n]);
            self.buf_len += n;
            self.file_size = self.file_size.saturating_add(n as u32);
            data = &data[n..];
            if self.buf_len == 512 && !self.flush_sector(sd) {
                return false;
            }
        }
        true
    }

    /// 刷新剩余不足一扇区的数据，并更新目录项 (first_cluster / file_size)
    pub fn finalize(&mut self, sd: &mut SdCard) -> bool {
        if self.buf_len > 0 {
            for b in &mut self.buf[self.buf_len..] {
                *b = 0;
            }
            if !self.flush_sector(sd) {
                return false;
            }
        }
        if self.first_cluster == 0 {
            // 空文件: 分配一个簇 (某些 FAT 工具不接受 first_cluster=0 的文件)
            let Some(c) = self.fs.alloc_cluster(sd, &mut self.alloc_hint) else {
                return false;
            };
            self.first_cluster = c;
            let zero = [0u8; 512];
            if !sd.write_block(self.fs.cluster_lba(c), &zero) {
                return false;
            }
        }
        self.fs
            .update_dir_entry(sd, self.dir_slot, self.first_cluster, self.file_size)
    }

    /// 录音结束: 刷新数据、更新目录项、回填 WAV 头中的 RIFF/data 大小
    pub fn finalize_wav(&mut self, sd: &mut SdCard) -> bool {
        if self.file_size < 44 {
            // 无有效 WAV 头
            return self.finalize(sd);
        }
        let data_size = self.file_size - 44;
        if !self.finalize(sd) {
            return false;
        }
        let lba = self.fs.cluster_lba(self.first_cluster);
        let mut sec = [0u8; 512];
        if !sd.read_block(lba, &mut sec) {
            return false;
        }
        wr32(&mut sec, 4, data_size.wrapping_add(36));
        wr32(&mut sec, 40, data_size);
        if !sd.write_block(lba, &sec) {
            return false;
        }
        crate::wwdg_pet();
        true
    }
}

impl Fat32 {
    fn fat_get(&self, sd: &mut SdCard, cluster: u32) -> Option<u32> {
        let fat_off = cluster.checked_mul(4)?;
        let sec = self.fat_lba + fat_off / 512;
        let idx = ((fat_off % 512) / 4) as usize;
        let mut b = [0u8; 512];
        if !sd.read_block(sec, &mut b) {
            return None;
        }
        Some(rd32(&b, idx * 4) & FAT_MASK)
    }

    /// 更新 FAT32 FSInfo 扇区中的空闲簇计数 (簇从未分配 <-> 已分配转换时调用)
    fn fsinfo_update_free(&self, sd: &mut SdCard, delta: i32) {
        let Some(lba) = self.fsinfo_lba else {
            return;
        };
        let mut sec = [0u8; 512];
        if !sd.read_block(lba, &mut sec) {
            return;
        }
        if rd32(&sec, 0) != 0x4161_5252 || rd32(&sec, 484) != 0x6141_7272 {
            return;
        }
        let free = rd32(&sec, 488);
        if free == 0xFFFF_FFFF {
            return;
        }
        let new_free = if delta < 0 {
            free.saturating_sub((-delta) as u32)
        } else {
            free.saturating_add(delta as u32)
        };
        wr32(&mut sec, 488, new_free);
        let _ = sd.write_block(lba, &sec);
        crate::wwdg_pet();
    }

    fn fat_set(&self, sd: &mut SdCard, cluster: u32, value: u32) -> bool {
        let Some(fat_off) = cluster.checked_mul(4) else {
            return false;
        };
        let sec = self.fat_lba + fat_off / 512;
        let idx = ((fat_off % 512) / 4) as usize;
        let mut b = [0u8; 512];
        let mut old_first = 0u32;
        for f in 0..self.num_fats {
            let s = sec + f * self.fat_sectors;
            if !sd.read_block(s, &mut b) {
                return false;
            }
            let old = rd32(&b, idx * 4);
            if f == 0 {
                old_first = old & FAT_MASK;
            }
            let new = (old & !FAT_MASK) | (value & FAT_MASK);
            wr32(&mut b, idx * 4, new);
            if !sd.write_block(s, &b) {
                return false;
            }
            crate::wwdg_pet();
        }
        let new_val = value & FAT_MASK;
        if old_first == 0 && new_val != 0 {
            self.fsinfo_update_free(sd, -1);
        } else if old_first != 0 && new_val == 0 {
            self.fsinfo_update_free(sd, 1);
        }
        true
    }

    fn alloc_cluster(&self, sd: &mut SdCard, hint: &mut u32) -> Option<u32> {
        let total = self.fat_sectors.checked_mul(128)?;
        let start = (*hint).max(2);
        let mut c = start;
        for _ in 0..total {
            if c >= total {
                c = 2;
                if total <= 3 {
                    break;
                }
            }
            if c < 2 {
                c = 2;
            }
            if self.fat_get(sd, c) == Some(0) {
                if !self.fat_set(sd, c, FAT_EOC) {
                    return None;
                }
                *hint = if c + 1 < total { c + 1 } else { 2 };
                return Some(c);
            }
            c += 1;
        }
        None
    }

    /// 在目录中查找空闲 32 字节目录项 (0xE5 或 0x00)；不足时扩展目录簇
    fn find_free_dir_slot(&self, sd: &mut SdCard, dir_cluster: u32) -> Option<DirSlot> {
        let mut cluster = dir_cluster;
        let mut prev_cluster = dir_cluster;
        let mut guard = 0u32;
        while cluster >= 2 && guard < 65536 {
            guard += 1;
            let base = self.cluster_lba(cluster);
            for sec_i in 0..self.sectors_per_cluster {
                let mut sec = [0u8; 512];
                if !sd.read_block(base + sec_i, &mut sec) {
                    return None;
                }
                for e in 0..16 {
                    let b0 = sec[e * 32];
                    let attr = sec[e * 32 + 11];
                    if b0 == 0x00 || (b0 == 0xE5) {
                        // 优先使用 0x00 之后的空位? 直接复用该槽即可
                        return Some(DirSlot {
                            sector: base + sec_i,
                            offset: (e * 32) as u16,
                        });
                    }
                    let _ = attr;
                }
            }
            prev_cluster = cluster;
            match self.fat_next(sd, cluster) {
                Some(next) => cluster = next,
                None => break,
            }
        }
        // 目录簇已满: 分配新簇并零初始化，链接到目录链
        let mut hint = 2u32;
        // 从目录最后簇附近开始找空闲簇可减少扫描，但简单起见从 2 开始
        let new_c = self.alloc_cluster(sd, &mut hint)?;
        let zero = [0u8; 512];
        for s in 0..self.sectors_per_cluster {
            if !sd.write_block(self.cluster_lba(new_c) + s, &zero) {
                return None;
            }
            crate::wwdg_pet();
        }
        if !self.fat_set(sd, prev_cluster, new_c) {
            return None;
        }
        Some(DirSlot {
            sector: self.cluster_lba(new_c),
            offset: 0,
        })
    }

    fn create_dir_entry(
        &self,
        sd: &mut SdCard,
        dir_cluster: u32,
        name83: &[u8; 11],
        attr: u8,
        first_cluster: u32,
        size: u32,
    ) -> Option<DirSlot> {
        let slot = self.find_free_dir_slot(sd, dir_cluster)?;
        let mut sec = [0u8; 512];
        if !sd.read_block(slot.sector, &mut sec) {
            return None;
        }
        let off = slot.offset as usize;
        for b in &mut sec[off..off + 32] {
            *b = 0;
        }
        sec[off..off + 11].copy_from_slice(name83);
        sec[off + 11] = attr;
        // 固定合法 DOS 时间: 2026-01-01 00:00:00
        let date: u16 = ((2026u16 - 1980) << 9) | (1 << 5) | 1;
        wr16(&mut sec, off + 14, 0); // CrtTime
        wr16(&mut sec, off + 16, date); // CrtDate
        wr16(&mut sec, off + 18, date); // LstAccDate
        wr16(&mut sec, off + 20, (first_cluster >> 16) as u16);
        wr16(&mut sec, off + 22, 0); // WrtTime
        wr16(&mut sec, off + 24, date); // WrtDate
        wr16(&mut sec, off + 26, first_cluster as u16);
        wr32(&mut sec, off + 28, size);
        if !sd.write_block(slot.sector, &sec) {
            return None;
        }
        crate::wwdg_pet();
        Some(slot)
    }

    fn update_dir_entry(
        &self,
        sd: &mut SdCard,
        slot: DirSlot,
        first_cluster: u32,
        size: u32,
    ) -> bool {
        let mut sec = [0u8; 512];
        if !sd.read_block(slot.sector, &mut sec) {
            return false;
        }
        let off = slot.offset as usize;
        wr16(&mut sec, off + 20, (first_cluster >> 16) as u16);
        wr16(&mut sec, off + 26, first_cluster as u16);
        wr32(&mut sec, off + 28, size);
        if !sd.write_block(slot.sector, &sec) {
            return false;
        }
        crate::wwdg_pet();
        true
    }
}

/// 解析 WAV 头 (RIFF/fmt/data)，支持 PCM 16-bit 44.1kHz 单声道/立体声
pub fn parse_wav(fs: &Fat32, sd: &mut SdCard, file: FileEntry) -> Option<WavInfo> {
    if file.size < 44 {
        return None;
    }
    let mut hdr = [0u8; 512];
    let n = fs.read_file_into(sd, file, &mut hdr)?;
    if n < 44 || &hdr[0..4] != b"RIFF" || &hdr[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12usize;
    let mut fmt_ok = false;
    let mut channels = 0u8;
    let mut frame_bytes = 0u8;
    while pos + 8 <= n {
        let id = &hdr[pos..pos + 4];
        let csize = rd32(&hdr, pos + 4) as usize;
        let body = pos + 8;
        if id == b"fmt " {
            if body + 16 > n {
                return None;
            }
            let audio_format = rd16(&hdr, body);
            let ch = rd16(&hdr, body + 2);
            let rate = rd32(&hdr, body + 4);
            let byte_rate = rd32(&hdr, body + 8);
            let block_align = rd16(&hdr, body + 12);
            let bits = rd16(&hdr, body + 14);
            if audio_format != 1
                || !(ch == 1 || ch == 2)
                || rate != 44_100
                || bits != 16
                || block_align != ch * 2
                || byte_rate != rate * block_align as u32
            {
                return None;
            }
            channels = ch as u8;
            frame_bytes = block_align as u8;
            fmt_ok = true;
        } else if id == b"data" {
            if !fmt_ok {
                return None;
            }
            let off = body as u32;
            if off > file.size {
                return None;
            }
            let avail = file.size - off;
            let size = (csize as u32).min(avail);
            if size < frame_bytes as u32 {
                return None;
            }
            return Some(WavInfo {
                channels,
                data_offset: off,
                data_size: size,
                frame_bytes,
            });
        }
        // chunk 大小按偶数字节对齐
        let step = csize + (csize & 1);
        if body + step > n {
            // 头中 chunk 超过 512 字节: 当前测试文件无此情况，拒绝
            return None;
        }
        pos = body + step;
    }
    None
}

/// 生成 8.3 原始目录项名称 (11 字节大写)；base 最多 8 字符，ext 最多 3 字符
pub fn make_name83(base: &[u8], ext: &[u8]) -> Option<[u8; 11]> {
    if base.is_empty() || base.len() > 8 || ext.len() > 3 {
        return None;
    }
    let mut out = [b' '; 11];
    for (i, &b) in base.iter().enumerate() {
        if !(b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            return None;
        }
        out[i] = b.to_ascii_uppercase();
    }
    for (i, &b) in ext.iter().enumerate() {
        if !(b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            return None;
        }
        out[8 + i] = b.to_ascii_uppercase();
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// 文件系统命令行支持: 列目录、stat、删除文件/空目录、容量统计
// ---------------------------------------------------------------------------
impl Fat32 {
    /// 统计 FAT 空闲簇数与总簇数 (返回 (free, total))
    pub fn free_clusters(&self, sd: &mut SdCard) -> Option<(u32, u32)> {
        let entries_total = self.fat_sectors.saturating_mul(128);
        let total = entries_total.saturating_sub(2);
        // 优先读取 FAT32 FSInfo 扇区 (O(1))，避免扫描整张 FAT 导致长时间阻塞
        if let Some(lba) = self.fsinfo_lba {
            let mut sec = [0u8; 512];
            if sd.read_block(lba, &mut sec)
                && rd32(&sec, 0) == 0x4161_5252
                && rd32(&sec, 484) == 0x6141_7272
            {
                let free = rd32(&sec, 488);
                if free <= total {
                    return Some((free, total));
                }
            }
        }
        // 回退: 扫描 FAT 统计空闲簇 (较慢，仅在 FSInfo 不可用时执行)
        let mut free = 0u32;
        for s in 0..self.fat_sectors {
            let mut sec = [0u8; 512];
            if !sd.read_block(self.fat_lba + s, &mut sec) {
                return None;
            }
            if s & 31 == 0 {
                crate::wwdg_pet();
            }
            for i in 0..128u32 {
                let cl = s * 128 + i;
                if cl < 2 || cl >= entries_total {
                    continue;
                }
                let v = rd32(&sec, (i * 4) as usize) & 0x0FFF_FFFF;
                if v == 0 {
                    free += 1;
                }
            }
        }
        Some((free, total))
    }

    /// 解析目录路径 -> 目录起始簇 (根目录或子目录)
    pub fn resolve_dir(&self, sd: &mut SdCard, path: &str) -> Option<u32> {
        let p = path.trim().trim_matches('/');
        if p.is_empty() || p == "." {
            return Some(self.root_cluster);
        }
        let e = self.find_path_any(sd, p)?;
        if e.attr & 0x10 != 0 && e.cluster >= 2 {
            Some(e.cluster)
        } else {
            None
        }
    }

    /// 列出目录中的 8.3 条目 (非 LFN/卷标/已删除)；回调参数: 名称, 大小, 属性
    pub fn list_dir<F: FnMut(&str, u32, u8)>(
        &self,
        sd: &mut SdCard,
        path: &str,
        mut cb: F,
    ) -> Option<u32> {
        let mut cluster = self.resolve_dir(sd, path)?;
        let mut count = 0u32;
        let mut guard = 0u32;
        while cluster >= 2 && guard < 65536 {
            guard += 1;
            let base = self.cluster_lba(cluster);
            for sec_i in 0..self.sectors_per_cluster {
                let mut sec = [0u8; 512];
                if !sd.read_block(base + sec_i, &mut sec) {
                    return None;
                }
                crate::wwdg_pet();
                for e in 0..16 {
                    let entry = &sec[e * 32..(e + 1) * 32];
                    if entry[0] == 0x00 {
                        return Some(count);
                    }
                    if entry[0] == 0xE5 {
                        continue;
                    }
                    let attr = entry[11];
                    if attr == 0x0F || attr & 0x08 != 0 {
                        continue;
                    }
                    let (nbuf, nlen) = format_short_name(&entry[0..11]);
                    let name = core::str::from_utf8(&nbuf[..nlen]).unwrap_or("?");
                    if name == "." || name == ".." {
                        continue;
                    }
                    cb(name, rd32(entry, 28), attr);
                    count += 1;
                }
            }
            match self.fat_next(sd, cluster) {
                Some(next) => cluster = next,
                None => break,
            }
        }
        Some(count)
    }

    fn link_cluster_of_path<'a>(&self, path: &'a str) -> Option<(&'a str, &'a str)> {
        let p = path.trim().trim_matches('/');
        if p.is_empty() || p == "." {
            return None;
        }
        match p.rfind('/') {
            Some(i) => Some((&p[..i], &p[i + 1..])),
            None => Some(("", p)),
        }
    }

    fn find_entry_with_slots(
        &self,
        sd: &mut SdCard,
        start_cluster: u32,
        target_lower: &str,
    ) -> Option<(FileEntry, [DirSlot; 20], usize, DirSlot)> {
        let mut dir_cluster = start_cluster;
        let mut lfn = [0xFFFFu16; 64];
        let mut lfn_len = 0usize;
        let mut lfn_active = false;
        let mut lfn_slots = [DirSlot {
            sector: 0,
            offset: 0,
        }; 20];
        let mut lfn_count = 0usize;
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
                    let slot = DirSlot {
                        sector: base + sec_i,
                        offset: (e * 32) as u16,
                    };
                    if first == 0xE5 {
                        lfn_active = false;
                        lfn_len = 0;
                        lfn_count = 0;
                        continue;
                    }
                    let attr = entry[11];
                    if attr == 0x0F {
                        let ord = first & 0x1F;
                        if ord == 0 || ord > 20 {
                            lfn_active = false;
                            lfn_count = 0;
                            continue;
                        }
                        let oslot = (ord - 1) as usize;
                        if first & 0x40 != 0 {
                            lfn = [0xFFFFu16; 64];
                            lfn_active = true;
                            lfn_len = 0;
                            lfn_count = 0;
                        }
                        if lfn_active && oslot < 5 {
                            Self::read_lfn_chars(entry, oslot, &mut lfn);
                            let end = (oslot + 1) * 13;
                            if end > lfn_len {
                                lfn_len = end.min(64);
                            }
                            if lfn_count < 20 {
                                lfn_slots[lfn_count] = slot;
                                lfn_count += 1;
                            }
                        } else {
                            lfn_active = false;
                            lfn_count = 0;
                        }
                        continue;
                    }
                    let matched = if attr & 0x08 != 0 {
                        false
                    } else {
                        Self::short_or_lfn_matches(
                            &entry[0..11],
                            &lfn,
                            if lfn_active { lfn_len } else { 0 },
                            target_lower,
                        )
                    };
                    if matched {
                        let hi = rd16(entry, 20) as u32;
                        let lo = rd16(entry, 26) as u32;
                        return Some((
                            FileEntry {
                                cluster: (hi << 16) | lo,
                                size: rd32(entry, 28),
                                attr,
                            },
                            lfn_slots,
                            lfn_count,
                            slot,
                        ));
                    }
                    lfn_active = false;
                    lfn_len = 0;
                    lfn_count = 0;
                }
            }
            match self.fat_next(sd, dir_cluster) {
                Some(next) => dir_cluster = next,
                None => break,
            }
        }
        None
    }

    fn mark_slots_deleted(&self, sd: &mut SdCard, slots: &[DirSlot]) -> bool {
        for s in slots {
            let mut sec = [0u8; 512];
            if !sd.read_block(s.sector, &mut sec) {
                return false;
            }
            let off = s.offset as usize;
            if off + 32 > 512 {
                return false;
            }
            sec[off] = 0xE5;
            if !sd.write_block(s.sector, &sec) {
                return false;
            }
            crate::wwdg_pet();
        }
        true
    }

    fn free_cluster_chain(&self, sd: &mut SdCard, start: u32) -> bool {
        let mut c = start;
        let mut guard = 0u32;
        while c >= 2 && c < 0x0FFF_FFF8 && guard < 2_000_000 {
            guard += 1;
            let Some(next) = self.fat_get(sd, c) else {
                return false;
            };
            if !self.fat_set(sd, c, 0) {
                return false;
            }
            if next >= 0x0FFF_FFF8 || next < 2 {
                break;
            }
            c = next;
        }
        true
    }

    fn lower_path_component<'a>(s: &'a str, buf: &'a mut [u8; 64]) -> Option<&'a str> {
        let b = s.as_bytes();
        if b.is_empty() || b.len() >= 64 {
            return None;
        }
        for (i, &ch) in b.iter().enumerate() {
            if ch >= 0x80 {
                return None;
            }
            buf[i] = if ch.is_ascii_uppercase() {
                ch + 32
            } else {
                ch
            };
        }
        core::str::from_utf8(&buf[..b.len()]).ok()
    }

    /// 删除文件：释放簇链并将目录项（含同组 LFN）标记为 0xE5
    pub fn delete_file(&self, sd: &mut SdCard, path: &str) -> Result<(), ()> {
        let (parent, name) = self.link_cluster_of_path(path).ok_or(())?;
        if name.is_empty() {
            return Err(());
        }
        let dir_cluster = self.resolve_dir(sd, parent).ok_or(())?;
        let mut lowbuf = [0u8; 64];
        let target = Self::lower_path_component(name, &mut lowbuf).ok_or(())?;
        let (file, lfn_slots, lfn_count, short_slot) = self
            .find_entry_with_slots(sd, dir_cluster, target)
            .ok_or(())?;
        if file.attr & 0x10 != 0 {
            return Err(()); // 目录需用 rmdir
        }
        if file.cluster >= 2 {
            if !self.free_cluster_chain(sd, file.cluster) {
                return Err(());
            }
        }
        let mut slots = [DirSlot {
            sector: 0,
            offset: 0,
        }; 21];
        for i in 0..lfn_count.min(20) {
            slots[i] = lfn_slots[i];
        }
        slots[lfn_count.min(20)] = short_slot;
        if !self.mark_slots_deleted(sd, &slots[..lfn_count.min(20) + 1]) {
            return Err(());
        }
        Ok(())
    }

    /// 删除空目录：目录内存在任何有效条目则失败
    pub fn delete_dir(&self, sd: &mut SdCard, path: &str) -> Result<(), ()> {
        let (parent, name) = self.link_cluster_of_path(path).ok_or(())?;
        if name.is_empty() {
            return Err(());
        }
        let dir_cluster = self.resolve_dir(sd, parent).ok_or(())?;
        let mut lowbuf = [0u8; 64];
        let target = Self::lower_path_component(name, &mut lowbuf).ok_or(())?;
        let (file, lfn_slots, lfn_count, short_slot) = self
            .find_entry_with_slots(sd, dir_cluster, target)
            .ok_or(())?;
        if file.attr & 0x10 == 0 || file.cluster < 2 {
            return Err(());
        }
        // 检查目录是否为空
        let mut cluster = file.cluster;
        let mut guard = 0u32;
        while cluster >= 2 && guard < 65536 {
            guard += 1;
            let base = self.cluster_lba(cluster);
            for sec_i in 0..self.sectors_per_cluster {
                let mut sec = [0u8; 512];
                if !sd.read_block(base + sec_i, &mut sec) {
                    return Err(());
                }
                for e in 0..16 {
                    let entry = &sec[e * 32..(e + 1) * 32];
                    if entry[0] == 0x00 {
                        break;
                    }
                    if entry[0] == 0xE5 || entry[11] == 0x0F || entry[11] & 0x08 != 0 {
                        continue;
                    }
                    return Err(()); // 非空目录
                }
            }
            match self.fat_next(sd, cluster) {
                Some(next) => cluster = next,
                None => break,
            }
        }
        if !self.free_cluster_chain(sd, file.cluster) {
            return Err(());
        }
        let mut slots = [DirSlot {
            sector: 0,
            offset: 0,
        }; 21];
        for i in 0..lfn_count.min(20) {
            slots[i] = lfn_slots[i];
        }
        slots[lfn_count.min(20)] = short_slot;
        if !self.mark_slots_deleted(sd, &slots[..lfn_count.min(20) + 1]) {
            return Err(());
        }
        Ok(())
    }
}

fn format_short_name(raw: &[u8]) -> ([u8; 13], usize) {
    let mut nlen = 8usize;
    while nlen > 0 && raw[nlen - 1] == b' ' {
        nlen -= 1;
    }
    let mut elen = 3usize;
    while elen > 0 && raw[8 + elen - 1] == b' ' {
        elen -= 1;
    }
    let mut out = [0u8; 13];
    let mut pos = 0usize;
    for &b in &raw[..nlen] {
        if pos < out.len() {
            out[pos] = if b.is_ascii_lowercase() { b } else { b.to_ascii_lowercase() };
            pos += 1;
        }
    }
    if elen > 0 {
        if pos < out.len() {
            out[pos] = b'.';
            pos += 1;
        }
        for &b in &raw[8..8 + elen] {
            if pos < out.len() {
                out[pos] = if b.is_ascii_lowercase() { b } else { b.to_ascii_lowercase() };
                pos += 1;
            }
        }
    }
    (out, pos)
}
