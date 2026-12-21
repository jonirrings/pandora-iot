#![allow(dead_code)]

//! 轻量级基线 JPEG (SOF0, 8-bit, Huffman, 1/3 分量) 解码器
//! 支持 240x240、4:4:4 / 4:2:2 / 4:2:0 采样，单次交错扫描，无重启间隔。
//! 解码工作内存放在链接器管理的 RAM2 `.ram2` 段中，逐 MCU 行输出 RGB565 行，
//! 不需要整帧缓冲。

use core::cell::UnsafeCell;
use core::mem::MaybeUninit;

pub const IMG_WIDTH: usize = 240;
pub const IMG_HEIGHT: usize = 240;
const PLANE_BYTES: usize = 12 * 1024;

const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

const COS: [f32; 64] = [
    1.000000000,
    0.980785280,
    0.923879533,
    0.831469612,
    0.707106781,
    0.555570233,
    0.382683432,
    0.195090322,
    1.000000000,
    0.831469612,
    0.382683432,
    -0.195090322,
    -0.707106781,
    -0.980785280,
    -0.923879533,
    -0.555570233,
    1.000000000,
    0.555570233,
    -0.382683432,
    -0.980785280,
    -0.707106781,
    0.195090322,
    0.923879533,
    0.831469612,
    1.000000000,
    0.195090322,
    -0.923879533,
    -0.555570233,
    0.707106781,
    0.831469612,
    -0.382683432,
    -0.980785280,
    1.000000000,
    -0.195090322,
    -0.923879533,
    0.555570233,
    0.707106781,
    -0.831469612,
    -0.382683432,
    0.980785280,
    1.000000000,
    -0.555570233,
    -0.382683432,
    0.980785280,
    -0.707106781,
    -0.195090322,
    0.923879533,
    -0.831469612,
    1.000000000,
    -0.831469612,
    0.382683432,
    0.195090322,
    -0.707106781,
    0.980785280,
    -0.923879533,
    0.555570233,
    1.000000000,
    -0.980785280,
    0.923879533,
    -0.831469612,
    0.707106781,
    -0.555570233,
    0.382683432,
    -0.195090322,
];

#[repr(C)]
struct HuffTable {
    valid: bool,
    mincode: [i32; 17],
    maxcode: [i32; 17],
    valptr: [i32; 17],
    values: [u8; 256],
}

#[repr(C)]
struct Comp {
    id: u8,
    h: u8,
    v: u8,
    tq: u8,
    dc_tbl: u8,
    ac_tbl: u8,
    pred: i32,
    plane_off: u16,
    stride: u16,
}

#[repr(C)]
pub struct JpegWork {
    huff: [HuffTable; 8],
    qt: [[u16; 64]; 4],
    comps: [Comp; 4],
    ncomp: u8,
    width: u16,
    height: u16,
    hmax: u8,
    vmax: u8,
    mcu_cols: u16,
    mcu_rows: u16,
    planes: [u8; PLANE_BYTES],
}

const _: () = assert!(core::mem::size_of::<JpegWork>() <= 32 * 1024);

struct ScanInfo {
    pos: usize,
    ns: usize,
    order: [u8; 3],
}

fn be16(d: &[u8], p: usize) -> Option<usize> {
    if p + 2 > d.len() {
        return None;
    }
    Some(((d[p] as usize) << 8) | d[p + 1] as usize)
}

fn build_huff(t: &mut HuffTable, bits: &[u8], vals: &[u8]) -> bool {
    let mut total = 0usize;
    for &b in bits {
        total += b as usize;
    }
    if total == 0 || total > 256 || vals.len() < total {
        return false;
    }
    t.valid = false;
    for len in 0..17 {
        t.mincode[len] = 0;
        t.maxcode[len] = -1;
        t.valptr[len] = 0;
    }
    let mut code = 0i32;
    let mut k = 0usize;
    for len in 1..=16 {
        let cnt = bits[len - 1] as usize;
        t.valptr[len] = k as i32;
        t.mincode[len] = code;
        if cnt > 0 {
            t.maxcode[len] = code + cnt as i32 - 1;
            code += cnt as i32;
            k += cnt;
        }
        if code > 0x1_0000 {
            return false;
        }
        code <<= 1;
    }
    for i in 0..total {
        t.values[i] = vals[i];
    }
    t.valid = true;
    true
}

fn parse_dqt(d: &[u8], mut p: usize, end: usize, work: &mut JpegWork) -> bool {
    while p < end {
        let pq_tq = d[p];
        p += 1;
        let pq = pq_tq >> 4;
        let tq = (pq_tq & 0x0F) as usize;
        if tq >= 4 {
            return false;
        }
        if pq == 0 {
            if p + 64 > end {
                return false;
            }
            for i in 0..64 {
                work.qt[tq][ZIGZAG[i]] = d[p + i] as u16;
            }
            p += 64;
        } else if pq == 1 {
            if p + 128 > end {
                return false;
            }
            for i in 0..64 {
                work.qt[tq][ZIGZAG[i]] = u16::from_be_bytes([d[p + i * 2], d[p + i * 2 + 1]]);
            }
            p += 128;
        } else {
            return false;
        }
    }
    true
}

fn parse_dht(d: &[u8], mut p: usize, end: usize, work: &mut JpegWork) -> bool {
    while p < end {
        if p + 17 > end {
            return false;
        }
        let tc_th = d[p];
        p += 1;
        let class = tc_th >> 4;
        let id = (tc_th & 0x0F) as usize;
        if class > 1 || id >= 4 {
            return false;
        }
        let bits = &d[p..p + 16];
        p += 16;
        let mut total = 0usize;
        for &b in bits {
            total += b as usize;
        }
        if total == 0 || total > 256 || p + total > end {
            return false;
        }
        let vals = &d[p..p + total];
        let idx = if class == 0 { id } else { 4 + id };
        if !build_huff(&mut work.huff[idx], bits, vals) {
            return false;
        }
        p += total;
    }
    true
}

fn parse_sof(d: &[u8], p: usize, end: usize, work: &mut JpegWork) -> bool {
    if p + 8 > end {
        return false;
    }
    let prec = d[p];
    let h = be16(d, p + 1).unwrap_or(0);
    let w = be16(d, p + 3).unwrap_or(0);
    let nc = d[p + 5] as usize;
    if prec != 8 || w != IMG_WIDTH || h != IMG_HEIGHT || (nc != 1 && nc != 3) {
        return false;
    }
    if p + 6 + nc * 3 > end {
        return false;
    }
    let mut hmax = 0u8;
    let mut vmax = 0u8;
    for i in 0..nc {
        let q = p + 6 + i * 3;
        let id = d[q];
        let hv = d[q + 1];
        let tq = d[q + 2];
        let ch = hv >> 4;
        let cv = hv & 0x0F;
        if !(1..=2).contains(&ch) || !(1..=2).contains(&cv) || tq >= 4 {
            return false;
        }
        let c = &mut work.comps[i];
        c.id = id;
        c.h = ch;
        c.v = cv;
        c.tq = tq;
        c.dc_tbl = 0;
        c.ac_tbl = 0;
        c.pred = 0;
        c.plane_off = 0;
        c.stride = 0;
        if ch > hmax {
            hmax = ch;
        }
        if cv > vmax {
            vmax = cv;
        }
    }
    let mcu_cols = (w + (8 * hmax as usize) - 1) / (8 * hmax as usize);
    let mcu_rows = (h + (8 * vmax as usize) - 1) / (8 * vmax as usize);
    let mut off = 0usize;
    for i in 0..nc {
        let ch = work.comps[i].h as usize;
        let cv = work.comps[i].v as usize;
        let stride = mcu_cols * ch * 8;
        let rows = cv * 8;
        let size = stride * rows;
        if off + size > PLANE_BYTES || stride > 0xFFFF || off > 0xFFFF {
            return false;
        }
        work.comps[i].plane_off = off as u16;
        work.comps[i].stride = stride as u16;
        off += size;
    }
    work.ncomp = nc as u8;
    work.width = w as u16;
    work.height = h as u16;
    work.hmax = hmax;
    work.vmax = vmax;
    work.mcu_cols = mcu_cols as u16;
    work.mcu_rows = mcu_rows as u16;
    true
}

fn parse_sos(d: &[u8], p: usize, end: usize, work: &mut JpegWork) -> Option<ScanInfo> {
    if p >= end {
        return None;
    }
    let ns = d[p] as usize;
    if ns == 0 || ns > 3 || ns != work.ncomp as usize {
        return None;
    }
    if p + 1 + ns * 2 > end {
        return None;
    }
    let mut order = [0u8; 3];
    let mut seen = [false; 4];
    for j in 0..ns {
        let cs = d[p + 1 + j * 2];
        let tdta = d[p + 1 + j * 2 + 1];
        let mut found = usize::MAX;
        for i in 0..work.ncomp as usize {
            if work.comps[i].id == cs {
                found = i;
                break;
            }
        }
        if found == usize::MAX || seen[found] {
            return None;
        }
        let dc = (tdta >> 4) as usize;
        let ac = (tdta & 0x0F) as usize;
        if dc >= 4 || ac >= 4 {
            return None;
        }
        if !work.huff[dc].valid || !work.huff[4 + ac].valid {
            return None;
        }
        work.comps[found].dc_tbl = dc as u8;
        work.comps[found].ac_tbl = ac as u8;
        seen[found] = true;
        order[j] = found as u8;
    }
    Some(ScanInfo {
        pos: end,
        ns,
        order,
    })
}

fn parse_jpeg(d: &[u8], work: &mut JpegWork) -> Option<ScanInfo> {
    if d.len() < 4 || d[0] != 0xFF || d[1] != 0xD8 {
        return None;
    }
    let mut pos = 2usize;
    let mut have_sof = false;
    loop {
        while pos < d.len() && d[pos] != 0xFF {
            pos += 1;
        }
        if pos >= d.len() {
            return None;
        }
        while pos < d.len() && d[pos] == 0xFF {
            pos += 1;
        }
        if pos >= d.len() {
            return None;
        }
        let marker = d[pos];
        pos += 1;
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if marker == 0xD9 {
            return None;
        }
        if marker == 0xD8 {
            continue;
        }
        let seg_len = be16(d, pos)?;
        if seg_len < 2 || pos + seg_len > d.len() {
            return None;
        }
        let start = pos + 2;
        let end = pos + seg_len;
        match marker {
            0xC0 => {
                if !parse_sof(d, start, end, work) {
                    return None;
                }
                have_sof = true;
            }
            0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB | 0xCD | 0xCE | 0xCF => {
                return None;
            }
            0xC4 => {
                if !parse_dht(d, start, end, work) {
                    return None;
                }
            }
            0xDB => {
                if !parse_dqt(d, start, end, work) {
                    return None;
                }
            }
            0xDD => {
                // 不支持非零重启间隔
                if start + 2 > end || be16(d, start)? != 0 {
                    return None;
                }
            }
            0xDA => {
                if !have_sof {
                    return None;
                }
                return parse_sos(d, start, end, work);
            }
            _ => {}
        }
        pos = end;
    }
}

struct BitReader<'a> {
    d: &'a [u8],
    pos: usize,
    buf: u32,
    bits: u8,
    hit_marker: bool,
}

impl<'a> BitReader<'a> {
    fn new(d: &'a [u8], pos: usize) -> Self {
        Self {
            d,
            pos,
            buf: 0,
            bits: 0,
            hit_marker: false,
        }
    }

    fn fill(&mut self) -> bool {
        if self.hit_marker || self.pos >= self.d.len() {
            return false;
        }
        let b = self.d[self.pos];
        if b != 0xFF {
            self.pos += 1;
            self.buf = (self.buf << 8) | b as u32;
            self.bits += 8;
            return true;
        }
        let mut p = self.pos + 1;
        while p < self.d.len() && self.d[p] == 0xFF {
            p += 1;
        }
        if p >= self.d.len() {
            self.pos = self.d.len();
            self.hit_marker = true;
            return false;
        }
        if self.d[p] == 0x00 {
            self.pos = p + 1;
            self.buf = (self.buf << 8) | 0xFF;
            self.bits += 8;
            true
        } else {
            self.hit_marker = true;
            false
        }
    }

    fn read_bit(&mut self) -> Option<u32> {
        if self.bits == 0 && !self.fill() {
            return None;
        }
        self.bits -= 1;
        Some((self.buf >> self.bits) & 1)
    }

    fn read_bits(&mut self, n: u8) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.read_bit()?;
        }
        Some(v)
    }

    fn decode_huff(&mut self, t: &HuffTable) -> Option<u8> {
        if !t.valid {
            return None;
        }
        let mut code = 0i32;
        for len in 1..=16 {
            code = (code << 1) | self.read_bit()? as i32;
            let max = t.maxcode[len];
            if max >= 0 && code <= max {
                let idx = (t.valptr[len] + (code - t.mincode[len])) as usize;
                if idx < 256 {
                    return Some(t.values[idx]);
                }
                return None;
            }
        }
        None
    }

    fn receive_extend(&mut self, size: u8) -> Option<i32> {
        if size == 0 {
            return Some(0);
        }
        if size > 16 {
            return None;
        }
        let v = self.read_bits(size)? as i32;
        let vt = 1 << (size - 1);
        if v < vt {
            Some(v - ((1 << size) - 1))
        } else {
            Some(v)
        }
    }
}

fn idct_store(coeff: &mut [i32; 64], qt: &[u16; 64], out: &mut [u8; 64]) {
    // 反量化 + 分离式 8x8 IDCT (f32，M4F 硬件 FPU)
    for i in 0..64 {
        coeff[i] *= qt[i] as i32;
    }
    let mut temp = [0.0f32; 64];
    for v in 0..8 {
        for x in 0..8 {
            let mut sum = 0.0f32;
            for u in 0..8 {
                let c = if u == 0 { 0.707_106_78 } else { 1.0 };
                sum += c * (coeff[v * 8 + u] as f32) * COS[x * 8 + u];
            }
            temp[v * 8 + x] = sum;
        }
    }
    for y in 0..8 {
        for x in 0..8 {
            let mut sum = 0.0f32;
            for v in 0..8 {
                let c = if v == 0 { 0.707_106_78 } else { 1.0 };
                sum += c * temp[v * 8 + x] * COS[y * 8 + v];
            }
            let val = sum * 0.25 + 128.0;
            out[y * 8 + x] = if val <= 0.0 {
                0
            } else if val >= 255.0 {
                255
            } else {
                (val + 0.5) as u8
            };
        }
    }
}

fn decode_block(
    br: &mut BitReader,
    dc: &HuffTable,
    ac: &HuffTable,
    pred: &mut i32,
    qt: &[u16; 64],
    out: &mut [u8; 64],
) -> bool {
    let mut coeff = [0i32; 64];
    let cat = match br.decode_huff(dc) {
        Some(v) if v <= 15 => v,
        _ => return false,
    };
    let diff = match br.receive_extend(cat) {
        Some(v) => v,
        None => return false,
    };
    *pred += diff;
    coeff[0] = *pred;
    let mut k = 1usize;
    while k < 64 {
        let sym = match br.decode_huff(ac) {
            Some(v) => v,
            None => return false,
        };
        if sym == 0x00 {
            break;
        }
        let run = (sym >> 4) as usize;
        let size = sym & 0x0F;
        if sym == 0xF0 {
            k += 16;
            continue;
        }
        if size == 0 || size > 15 {
            return false;
        }
        k += run;
        if k >= 64 {
            return false;
        }
        let v = match br.receive_extend(size) {
            Some(v) => v,
            None => return false,
        };
        coeff[ZIGZAG[k]] = v;
        k += 1;
    }
    idct_store(&mut coeff, qt, out);
    true
}

fn clamp8(v: i32) -> u8 {
    if v < 0 {
        0
    } else if v > 255 {
        255
    } else {
        v as u8
    }
}

fn rgb565(r: i32, g: i32, b: i32) -> u16 {
    let r = clamp8(r) as u16;
    let g = clamp8(g) as u16;
    let b = clamp8(b) as u16;
    ((r & 0xF8) << 8) | ((g & 0xFC) << 3) | (b >> 3)
}

/// JPEG 解码工作区放在链接器管理的 `.ram2` (RAM2) 段中
#[repr(align(8))]
struct JpegWorkCell(UnsafeCell<MaybeUninit<JpegWork>>);
unsafe impl Sync for JpegWorkCell {}

#[unsafe(link_section = ".ram2")]
static JPEG_WORK: JpegWorkCell = JpegWorkCell(UnsafeCell::new(MaybeUninit::uninit()));

/// 解码 JPEG 数据并逐行回调 RGB565 像素 (240 宽)；回调返回 false 中止。
pub fn decode<F: FnMut(u16, &[u16]) -> bool>(data: &[u8], emit: F) -> bool {
    unsafe {
        let ptr = JPEG_WORK.0.get() as *mut JpegWork;
        core::ptr::write_bytes(ptr as *mut u8, 0, core::mem::size_of::<JpegWork>());
        decode_with_work(data, &mut *ptr, emit)
    }
}

/// 使用调用方提供的工作内存解码（供主机端单元测试复用）。
pub fn decode_with_work<F: FnMut(u16, &[u16]) -> bool>(
    data: &[u8],
    work: &mut JpegWork,
    mut emit: F,
) -> bool {
    let scan = match parse_jpeg(data, work) {
        Some(s) => s,
        None => return false,
    };
    let mut br = BitReader::new(data, scan.pos);
    let JpegWork {
        huff,
        qt,
        comps,
        ncomp,
        width,
        height,
        hmax,
        vmax,
        mcu_cols,
        mcu_rows,
        planes,
    } = work;
    let ncomp = *ncomp as usize;
    let width = *width as usize;
    let height = *height as usize;
    let hmax = *hmax as usize;
    let vmax = *vmax as usize;
    let mcu_cols = *mcu_cols as usize;
    let mcu_rows = *mcu_rows as usize;
    let mut pixels = [0u16; IMG_WIDTH];
    for my in 0..mcu_rows {
        for mx in 0..mcu_cols {
            for si in 0..scan.ns {
                let ci = scan.order[si] as usize;
                let comp = &mut comps[ci];
                let dc = &huff[comp.dc_tbl as usize];
                let ac = &huff[4 + comp.ac_tbl as usize];
                let qtbl = &qt[comp.tq as usize];
                let ch = comp.h as usize;
                let cv = comp.v as usize;
                let off = comp.plane_off as usize;
                let stride = comp.stride as usize;
                for by in 0..cv {
                    for bx in 0..ch {
                        let mut block = [0u8; 64];
                        if !decode_block(&mut br, dc, ac, &mut comp.pred, qtbl, &mut block) {
                            return false;
                        }
                        let x0 = (mx * ch + bx) * 8;
                        let y0 = by * 8;
                        for dy in 0..8 {
                            let dst = off + (y0 + dy) * stride + x0;
                            if dst + 8 > off + stride * (cv * 8) {
                                return false;
                            }
                            planes[dst..dst + 8].copy_from_slice(&block[dy * 8..dy * 8 + 8]);
                        }
                    }
                }
            }
        }
        for y_rel in 0..(8 * vmax) {
            let y = my * 8 * vmax + y_rel;
            if y >= height {
                break;
            }
            for x in 0..width {
                let mut s = [0i32; 3];
                for ci in 0..ncomp {
                    let comp = &comps[ci];
                    let cx = x * comp.h as usize / hmax;
                    let cy = y_rel * comp.v as usize / vmax;
                    let idx = comp.plane_off as usize + cy * comp.stride as usize + cx;
                    s[ci] = planes[idx] as i32;
                }
                pixels[x] = if ncomp == 1 {
                    rgb565(s[0], s[0], s[0])
                } else {
                    let yv = s[0];
                    let cb = s[1] - 128;
                    let cr = s[2] - 128;
                    let r = yv + ((91_881 * cr + 32_768) >> 16);
                    let g = yv - ((22_554 * cb + 46_802 * cr + 32_768) >> 16);
                    let b = yv + ((116_130 * cb + 32_768) >> 16);
                    rgb565(r, g, b)
                };
            }
            if !emit(y as u16, &pixels[..width]) {
                return false;
            }
        }
    }
    true
}
