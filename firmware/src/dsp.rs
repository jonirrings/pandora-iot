#![allow(dead_code)]

//! 实验 33: DSP 基础数学 / FFT / FIR 滤波
//! 使用 FPU f32 实现 128 点基-2 复数 FFT (旋转因子查表) 与 8 抽头移动平均 FIR；
//! 内置与官方例程类似的多频测试信号 (187.5Hz / 750Hz / 1500Hz @ 8kHz 采样)，
//! 通过 `dsp` 命令运行并输出峰值频点/耗时。

use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, Ordering};

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::Instant;

const N: usize = 128;
const HALF: usize = N / 2;
const FS: f32 = 8000.0;
const TWO_PI: f32 = 6.283_185_5;

/// cos(2*pi*k/128), k=0..127；sin(x) = cos(x - pi/2) = COS128[(k - 32) mod 128]
const COS128: [f32; N] = [
    1.00000000,
    0.99879546,
    0.99518473,
    0.98917651,
    0.98078528,
    0.97003125,
    0.95694034,
    0.94154407,
    0.92387953,
    0.90398929,
    0.88192126,
    0.85772861,
    0.83146961,
    0.80320753,
    0.77301045,
    0.74095113,
    0.70710678,
    0.67155895,
    0.63439328,
    0.59569930,
    0.55557023,
    0.51410274,
    0.47139674,
    0.42755509,
    0.38268343,
    0.33688985,
    0.29028468,
    0.24298018,
    0.19509032,
    0.14673047,
    0.09801714,
    0.04906767,
    0.00000000,
    -0.04906767,
    -0.09801714,
    -0.14673047,
    -0.19509032,
    -0.24298018,
    -0.29028468,
    -0.33688985,
    -0.38268343,
    -0.42755509,
    -0.47139674,
    -0.51410274,
    -0.55557023,
    -0.59569930,
    -0.63439328,
    -0.67155895,
    -0.70710678,
    -0.74095113,
    -0.77301045,
    -0.80320753,
    -0.83146961,
    -0.85772861,
    -0.88192126,
    -0.90398929,
    -0.92387953,
    -0.94154407,
    -0.95694034,
    -0.97003125,
    -0.98078528,
    -0.98917651,
    -0.99518473,
    -0.99879546,
    -1.00000000,
    -0.99879546,
    -0.99518473,
    -0.98917651,
    -0.98078528,
    -0.97003125,
    -0.95694034,
    -0.94154407,
    -0.92387953,
    -0.90398929,
    -0.88192126,
    -0.85772861,
    -0.83146961,
    -0.80320753,
    -0.77301045,
    -0.74095113,
    -0.70710678,
    -0.67155895,
    -0.63439328,
    -0.59569930,
    -0.55557023,
    -0.51410274,
    -0.47139674,
    -0.42755509,
    -0.38268343,
    -0.33688985,
    -0.29028468,
    -0.24298018,
    -0.19509032,
    -0.14673047,
    -0.09801714,
    -0.04906767,
    -0.00000000,
    0.04906767,
    0.09801714,
    0.14673047,
    0.19509032,
    0.24298018,
    0.29028468,
    0.33688985,
    0.38268343,
    0.42755509,
    0.47139674,
    0.51410274,
    0.55557023,
    0.59569930,
    0.63439328,
    0.67155895,
    0.70710678,
    0.74095113,
    0.77301045,
    0.80320753,
    0.83146961,
    0.85772861,
    0.88192126,
    0.90398929,
    0.92387953,
    0.94154407,
    0.95694034,
    0.97003125,
    0.98078528,
    0.98917651,
    0.99518473,
    0.99879546,
];

#[inline]
fn cos_idx(k: usize) -> f32 {
    COS128[k & (N - 1)]
}

#[inline]
fn sin_idx(k: usize) -> f32 {
    COS128[(k + N - 32) & (N - 1)]
}

#[inline]
fn sqrt_f32(x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    // 位级快速初值 + 3 次 Newton 迭代
    let mut y = f32::from_bits((x.to_bits() >> 1) + 0x1FC0_0000);
    for _ in 0..4 {
        y = 0.5 * (y + x / y);
    }
    y
}

struct DspBuf {
    re: [f32; N],
    im: [f32; N],
}

static BUF: Mutex<CriticalSectionRawMutex, RefCell<DspBuf>> = Mutex::new(RefCell::new(DspBuf {
    re: [0.0; N],
    im: [0.0; N],
}));

pub static DSP_LAST_US: AtomicU32 = AtomicU32::new(0);
pub static DSP_PEAK_BIN: AtomicU32 = AtomicU32::new(0);
pub static DSP_PEAK_HZ: AtomicU32 = AtomicU32::new(0);
pub static DSP_PEAK_MAG: AtomicU32 = AtomicU32::new(0);
pub static DSP_PEAK2_BIN: AtomicU32 = AtomicU32::new(0);
pub static DSP_PEAK2_HZ: AtomicU32 = AtomicU32::new(0);
pub static DSP_PEAK2_MAG: AtomicU32 = AtomicU32::new(0);
pub static DSP_PEAK3_BIN: AtomicU32 = AtomicU32::new(0);
pub static DSP_PEAK3_HZ: AtomicU32 = AtomicU32::new(0);
pub static DSP_PEAK3_MAG: AtomicU32 = AtomicU32::new(0);
pub static DSP_FIR_DC: AtomicI32 = AtomicI32::new(0);
pub static DSP_FIR_ALT: AtomicI32 = AtomicI32::new(0);
pub static DSP_FIR_OK: AtomicBool = AtomicBool::new(false);
pub static DSP_PRESET: AtomicU8 = AtomicU8::new(0);

#[derive(Clone, Copy, Default)]
pub struct FftPeak {
    pub bin: u16,
    pub freq_hz: u16,
    pub mag: u32,
}

#[derive(Clone, Copy, Default)]
pub struct DspReport {
    pub fft_us: u32,
    pub peaks: [FftPeak; 3],
    pub fir_dc: i16,
    pub fir_alt: i16,
    pub fir_ok: bool,
}

fn fft_radix2(re: &mut [f32; N], im: &mut [f32; N]) {
    // 位反转重排
    let mut j = 0usize;
    for i in 1..N {
        let mut bit = N >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    // 蝶形运算；stage len=2,4,...128，twiddle 步长 N/len
    let mut len = 2usize;
    while len <= N {
        let half = len / 2;
        let step = N / len;
        for k in 0..half {
            let idx = k * step;
            let wr = cos_idx(idx);
            let wi = -sin_idx(idx);
            let mut i = 0usize;
            while i < N {
                let a = i + k;
                let b = a + half;
                let tr = re[b] * wr - im[b] * wi;
                let ti = re[b] * wi + im[b] * wr;
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
                i += len;
            }
        }
        len <<= 1;
    }
}

fn fir_ma8() -> (i16, i16) {
    // 8 抽头移动平均: 验证直流通过 (100) 与 fs/2 交替信号被抑制 (约 0)
    let mut last_dc = 0.0f32;
    let mut last_alt = 0.0f32;
    for i in 0..N {
        let mut sum_dc = 0.0f32;
        let mut sum_alt = 0.0f32;
        for k in 0..8 {
            if i >= k {
                sum_dc += 100.0;
                let sgn = if (i - k) & 1 == 0 { 100.0 } else { -100.0 };
                sum_alt += sgn;
            }
        }
        last_dc = sum_dc / 8.0;
        last_alt = sum_alt / 8.0;
    }
    (
        (if last_dc >= 0.0 {
            last_dc + 0.5
        } else {
            last_dc - 0.5
        }) as i16,
        (if last_alt >= 0.0 {
            last_alt + 0.5
        } else {
            last_alt - 0.5
        }) as i16,
    )
}

pub fn run() -> DspReport {
    run_preset(DSP_PRESET.load(Ordering::Relaxed))
}

/// 运行 FFT/FIR 测试并按 preset 构造不同输入信号:
/// 0: 多频 3/12/24 (187.5/750/1500Hz) 1: 5/10/40 (312/625/2500Hz) 2: 主峰单频 32 (2000Hz)
pub fn run_preset(preset: u8) -> DspReport {
    let preset = preset % 3;
    DSP_PRESET.store(preset, Ordering::Relaxed);
    crate::wwdg_pet();
    let report = BUF.lock(|cell| {
        let mut b = cell.borrow_mut();
        let DspBuf { re, im } = &mut *b;
        for i in 0..N {
            let idx = i & (N - 1);
            re[i] = match preset {
                0 => {
                    // 直流 100 + 10*sin(3) + 30*sin(12) + 50*cos(24)
                    let s3 = sin_idx((idx * 3) & (N - 1));
                    let s12 = sin_idx((idx * 12) & (N - 1));
                    let c24 = cos_idx((idx * 24) & (N - 1));
                    100.0 + 10.0 * s3 + 30.0 * s12 + 50.0 * c24
                }
                1 => {
                    // 直流 50 + 20*sin(5) + 60*cos(10) + 15*sin(40)
                    let s5 = sin_idx((idx * 5) & (N - 1));
                    let c10 = cos_idx((idx * 10) & (N - 1));
                    let s40 = sin_idx((idx * 40) & (N - 1));
                    50.0 + 20.0 * s5 + 60.0 * c10 + 15.0 * s40
                }
                _ => {
                    // 直流 100 + 80*cos(32) + 10*sin(8)
                    let c32 = cos_idx((idx * 32) & (N - 1));
                    let s8 = sin_idx((idx * 8) & (N - 1));
                    100.0 + 80.0 * c32 + 10.0 * s8
                }
            };
            im[i] = 0.0;
        }
        let t0 = Instant::now();
        fft_radix2(re, im);
        let fft_us = t0.elapsed().as_micros() as u32;
        // 计算单边幅度 (排除 DC 分量)，插入排序保留前 3 大峰值
        let mut peaks = [FftPeak::default(); 3];
        for k in 1..=HALF {
            let mag_f = sqrt_f32(re[k] * re[k] + im[k] * im[k]);
            let mag = (mag_f + 0.5) as u32;
            for p in 0..3 {
                if mag > peaks[p].mag {
                    for q in (p + 1..3).rev() {
                        peaks[q] = peaks[q - 1];
                    }
                    peaks[p] = FftPeak {
                        bin: k as u16,
                        freq_hz: ((k as f32) * FS / N as f32 + 0.5) as u16,
                        mag,
                    };
                    break;
                }
            }
        }
        let (fir_dc, fir_alt) = fir_ma8();
        let fir_ok = (fir_dc - 100).abs() <= 1 && fir_alt.abs() <= 1;
        DspReport {
            fft_us,
            peaks,
            fir_dc,
            fir_alt,
            fir_ok,
        }
    });
    DSP_LAST_US.store(report.fft_us, Ordering::Relaxed);
    DSP_PEAK_BIN.store(report.peaks[0].bin as u32, Ordering::Relaxed);
    DSP_PEAK_HZ.store(report.peaks[0].freq_hz as u32, Ordering::Relaxed);
    DSP_PEAK_MAG.store(report.peaks[0].mag, Ordering::Relaxed);
    DSP_PEAK2_BIN.store(report.peaks[1].bin as u32, Ordering::Relaxed);
    DSP_PEAK2_HZ.store(report.peaks[1].freq_hz as u32, Ordering::Relaxed);
    DSP_PEAK2_MAG.store(report.peaks[1].mag, Ordering::Relaxed);
    DSP_PEAK3_BIN.store(report.peaks[2].bin as u32, Ordering::Relaxed);
    DSP_PEAK3_HZ.store(report.peaks[2].freq_hz as u32, Ordering::Relaxed);
    DSP_PEAK3_MAG.store(report.peaks[2].mag, Ordering::Relaxed);
    DSP_FIR_DC.store(report.fir_dc as i32, Ordering::Relaxed);
    DSP_FIR_ALT.store(report.fir_alt as i32, Ordering::Relaxed);
    DSP_FIR_OK.store(report.fir_ok, Ordering::Relaxed);
    crate::wwdg_pet();
    report
}

pub fn preset() -> u8 {
    DSP_PRESET.load(Ordering::Relaxed)
}

pub fn peak2_bin() -> u32 {
    DSP_PEAK2_BIN.load(Ordering::Relaxed)
}

pub fn peak2_hz() -> u32 {
    DSP_PEAK2_HZ.load(Ordering::Relaxed)
}

pub fn peak2_mag() -> u32 {
    DSP_PEAK2_MAG.load(Ordering::Relaxed)
}

pub fn peak3_bin() -> u32 {
    DSP_PEAK3_BIN.load(Ordering::Relaxed)
}

pub fn peak3_hz() -> u32 {
    DSP_PEAK3_HZ.load(Ordering::Relaxed)
}

pub fn peak3_mag() -> u32 {
    DSP_PEAK3_MAG.load(Ordering::Relaxed)
}

pub fn fir_dc() -> i32 {
    DSP_FIR_DC.load(Ordering::Relaxed)
}

pub fn fir_alt() -> i32 {
    DSP_FIR_ALT.load(Ordering::Relaxed)
}

pub fn last_us() -> u32 {
    DSP_LAST_US.load(Ordering::Relaxed)
}

pub fn peak_bin() -> u32 {
    DSP_PEAK_BIN.load(Ordering::Relaxed)
}

pub fn peak_hz() -> u32 {
    DSP_PEAK_HZ.load(Ordering::Relaxed)
}

pub fn peak_mag() -> u32 {
    DSP_PEAK_MAG.load(Ordering::Relaxed)
}

pub fn fir_ok() -> bool {
    DSP_FIR_OK.load(Ordering::Relaxed)
}
