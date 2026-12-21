#![allow(dead_code)]

//! 音频播放/录音任务 (实验 30/31)
//! - SAI1 Block A: Master TX (44.1kHz/16bit/立体声，PLLSAI2 提供 45.142857MHz SAI 时钟)
//! - SAI1 Block B: Slave RX 同步录音 (录音时使用)
//! - 缓冲区放在链接器管理的 RAM2 `.ram2` 段中，避免占用主 SRAM 栈；启动时由 ram2::clear_all() 清零。

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicI32, AtomicU8, AtomicU32, Ordering};

use embassy_stm32::Peri;
use embassy_stm32::peripherals::{DMA2_CH1, DMA2_CH2, PE2, PE3, PE4, PE5, PE6, SAI1};
use embassy_stm32::sai::{
    self, Config, DataSize, FifoThreshold, FrameSyncDefinition, FrameSyncOffset, FrameSyncPolarity,
    MasterClockDivider, Mode, OutputDrive, Protocol, Sai, SlotSize, StereoMono, SyncInput, TxRx,
    word,
};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Timer};

use crate::fat32::{self, Fat32, FatFileWriter, FileCursor};
use crate::sd_card::SdCard;

pub const TRACK_COUNT: usize = 3;
pub const TRACK_PATHS: [&str; TRACK_COUNT] =
    ["AUDIO/TONE.WAV", "AUDIO/CHORD.WAV", "AUDIO/STEREO.WAV"];
pub const TRACK_NAMES: [&str; TRACK_COUNT] = ["TONE.WAV", "CHORD.WAV", "STEREO.WAV"];

pub const STATE_IDLE: u8 = 0;
pub const STATE_PLAYING: u8 = 1;
pub const STATE_PAUSED: u8 = 2;
pub const STATE_RECORDING: u8 = 3;
pub const STATE_SAVED: u8 = 4;
pub const STATE_ERROR: u8 = 5;

pub const ERR_NONE: i32 = 0;
pub const ERR_OPEN: i32 = 1;
pub const ERR_WAV: i32 = 2;
pub const ERR_SAI: i32 = 3;
pub const ERR_SD: i32 = 4;
pub const ERR_REC_NAME: i32 = 5;
pub const ERR_MIC: i32 = 6;

const CHUNK_BYTES: usize = 1024;
const CHUNK_U16: usize = 512; // 1024 bytes / 2
const RING_U16: usize = 6144; // 12KB = 69.7ms 立体声
const REC_TX_RING_U16: usize = 256;

#[repr(align(8))]
struct Ram2Buf<T, const N: usize>(UnsafeCell<[T; N]>);
unsafe impl<T, const N: usize> Sync for Ram2Buf<T, N> {}

#[unsafe(link_section = ".ram2")]
static AUDIO_CHUNK: Ram2Buf<u8, CHUNK_BYTES> = Ram2Buf(UnsafeCell::new([0u8; CHUNK_BYTES]));
#[unsafe(link_section = ".ram2")]
static AUDIO_PCM: Ram2Buf<u16, CHUNK_U16> = Ram2Buf(UnsafeCell::new([0u16; CHUNK_U16]));
#[unsafe(link_section = ".ram2")]
static AUDIO_REC_TX: Ram2Buf<u16, REC_TX_RING_U16> =
    Ram2Buf(UnsafeCell::new([0u16; REC_TX_RING_U16]));
#[unsafe(link_section = ".ram2")]
static AUDIO_RING: Ram2Buf<u16, RING_U16> = Ram2Buf(UnsafeCell::new([0u16; RING_U16]));

fn audio_chunk_ptr() -> *mut u8 {
    AUDIO_CHUNK.0.get().cast::<u8>()
}

fn audio_pcm_ptr() -> *mut u16 {
    AUDIO_PCM.0.get().cast::<u16>()
}

fn audio_rec_tx_ptr() -> *mut u16 {
    AUDIO_REC_TX.0.get().cast::<u16>()
}

fn audio_ring_ptr() -> *mut u16 {
    AUDIO_RING.0.get().cast::<u16>()
}
const MAX_TRACKS: usize = 32;
const MAX_REC_SCAN: u16 = 99;

#[derive(Clone, Copy)]
pub enum AudioCmd {
    StartPlay(u8),
    StartPlayLastRecord,
    TogglePause,
    NextTrack,
    Stop,
    StartRecord,
    StopRecord,
    SetTrack(u8),
}

pub static AUDIO_CMD: Channel<CriticalSectionRawMutex, AudioCmd, 4> = Channel::new();
static STATE: AtomicU8 = AtomicU8::new(STATE_IDLE);
static TRACK: AtomicU8 = AtomicU8::new(0);
static TRACK_TOTAL: AtomicU8 = AtomicU8::new(TRACK_COUNT as u8);
static TRACK_REC: AtomicU8 = AtomicU8::new(0);
static POS_FRAMES: AtomicU32 = AtomicU32::new(0);
static TOTAL_FRAMES: AtomicU32 = AtomicU32::new(0);
static REC_BYTES: AtomicU32 = AtomicU32::new(0);
static REC_INDEX: AtomicU8 = AtomicU8::new(0);
static LAST_ERR: AtomicI32 = AtomicI32::new(ERR_NONE);

pub fn state() -> u8 {
    STATE.load(Ordering::Relaxed)
}
pub fn track() -> u8 {
    TRACK.load(Ordering::Relaxed)
}
pub fn track_total() -> u8 {
    TRACK_TOTAL.load(Ordering::Relaxed)
}
pub fn track_rec_num() -> u8 {
    TRACK_REC.load(Ordering::Relaxed)
}
pub fn pos_frames() -> u32 {
    POS_FRAMES.load(Ordering::Relaxed)
}
pub fn total_frames() -> u32 {
    TOTAL_FRAMES.load(Ordering::Relaxed)
}
pub fn rec_bytes() -> u32 {
    REC_BYTES.load(Ordering::Relaxed)
}
pub fn rec_index() -> u8 {
    REC_INDEX.load(Ordering::Relaxed)
}
pub fn last_error() -> i32 {
    LAST_ERR.load(Ordering::Relaxed)
}
pub fn send(cmd: AudioCmd) -> bool {
    AUDIO_CMD.try_send(cmd).is_ok()
}

embassy_stm32::bind_interrupts!(struct AudioDmaIrqs {
    DMA2_CHANNEL1 => embassy_stm32::dma::InterruptHandler<DMA2_CH1>;
    DMA2_CHANNEL2 => embassy_stm32::dma::InterruptHandler<DMA2_CH2>;
});

fn sai_config(tx: bool) -> Config {
    let mut c = Config::new();
    c.mode = if tx { Mode::Master } else { Mode::Slave };
    c.tx_rx = if tx {
        TxRx::Transmitter
    } else {
        TxRx::Receiver
    };
    c.sync_input = if tx {
        SyncInput::None
    } else {
        SyncInput::Internal
    };
    c.protocol = Protocol::Free;
    c.slot_size = SlotSize::Channel32;
    c.slot_count = word::U4(2);
    c.slot_enable = 0b11;
    c.first_bit_offset = word::U5(0);
    c.data_size = DataSize::Data16;
    c.stereo_mono = StereoMono::Stereo;
    c.bit_order = sai::BitOrder::MsbFirst;
    c.frame_sync_offset = FrameSyncOffset::BeforeFirstBit;
    c.frame_sync_polarity = FrameSyncPolarity::ActiveLow;
    c.frame_sync_active_level_length = word::U7(32);
    c.frame_sync_definition = FrameSyncDefinition::ChannelIdentification;
    c.frame_length = 64;
    // 官方例程: TX 用 RisingEdge 宏 -> 硬件 CKSTR=0；RX 用 RisingEdge -> CKSTR=1
    c.clock_strobe = if tx {
        sai::ClockStrobe::Falling
    } else {
        sai::ClockStrobe::Rising
    };
    c.output_drive = OutputDrive::Immediately;
    c.master_clock_divider = MasterClockDivider::DIV4; // MCKDIV raw=2 -> /4
    c.nodiv = false;
    c.fifo_threshold = FifoThreshold::Quarter;
    c.is_high_impedance_on_inactive_slot = false;
    c
}

struct Playlist {
    paths: [[u8; 20]; MAX_TRACKS],
    lens: [u8; MAX_TRACKS],
    rec_nums: [u8; MAX_TRACKS],
    count: usize,
}

impl Playlist {
    fn new() -> Self {
        Self {
            paths: [[0u8; 20]; MAX_TRACKS],
            lens: [0u8; MAX_TRACKS],
            rec_nums: [0u8; MAX_TRACKS],
            count: 0,
        }
    }
    fn push(&mut self, path: &[u8], rec_num: u8) {
        if self.count >= MAX_TRACKS || path.len() > 20 {
            return;
        }
        self.paths[self.count][..path.len()].copy_from_slice(path);
        self.lens[self.count] = path.len() as u8;
        self.rec_nums[self.count] = rec_num;
        self.count += 1;
    }
    fn path(&self, i: usize) -> &str {
        let len = self.lens[i] as usize;
        core::str::from_utf8(&self.paths[i][..len]).unwrap_or("")
    }
}

struct PlayCtx {
    track: usize,
    cursor: Option<FileCursor>,
    wav: Option<fat32::WavInfo>,
    paused: bool,
    zeroed: bool,
    failed_tries: usize,
}

async fn build_playlist(sd_mutex: &'static Mutex<CriticalSectionRawMutex, SdCard>) -> Playlist {
    let mut pl = Playlist::new();
    for p in TRACK_PATHS {
        pl.push(p.as_bytes(), 0);
    }
    let mut sd = sd_mutex.lock().await;
    if let Some(fs) = Fat32::mount(&mut sd) {
        for n in 1u16..=MAX_REC_SCAN {
            if pl.count >= MAX_TRACKS {
                break;
            }
            let mut path = [0u8; 16];
            path[0..6].copy_from_slice(b"AUDIO/");
            path[6] = b'R';
            path[7] = b'E';
            path[8] = b'C';
            path[9] = b'0' + ((n / 100) % 10) as u8;
            path[10] = b'0' + ((n / 10) % 10) as u8;
            path[11] = b'0' + (n % 10) as u8;
            path[12] = b'.';
            path[13] = b'W';
            path[14] = b'A';
            path[15] = b'V';
            let s = core::str::from_utf8(&path).unwrap_or("");
            if fs.find_path(&mut sd, s).is_some() {
                pl.push(&path, n as u8);
            }
        }
    }
    pl
}

async fn open_track(
    sd_mutex: &'static Mutex<CriticalSectionRawMutex, SdCard>,
    path: &str,
) -> Option<(FileCursor, fat32::WavInfo)> {
    let mut sd = sd_mutex.lock().await;
    let fs = Fat32::mount(&mut sd)?;
    let file = fs.find_path(&mut sd, path)?;
    let wav = fat32::parse_wav(&fs, &mut sd, file)?;
    let cursor = FileCursor::new(&fs, &mut sd, file, wav.data_offset, wav.data_size)?;
    Some((cursor, wav))
}

fn acquire_pcm() -> &'static mut [u16] {
    unsafe { core::slice::from_raw_parts_mut(audio_pcm_ptr(), CHUNK_U16) }
}

fn acquire_bytes() -> &'static mut [u8] {
    unsafe { core::slice::from_raw_parts_mut(audio_chunk_ptr(), CHUNK_BYTES) }
}

async fn run_playback(
    sai_peri: &Peri<'static, SAI1>,
    pe2: &Peri<'static, PE2>,
    pe4: &Peri<'static, PE4>,
    pe5: &Peri<'static, PE5>,
    pe6: &Peri<'static, PE6>,
    dma_tx: &Peri<'static, DMA2_CH1>,
    sd_mutex: &'static Mutex<CriticalSectionRawMutex, SdCard>,
    start_track: u8,
    start_last_record: bool,
) {
    // 清空 TX DMA 环形缓冲为 0，确保欠载时输出静音而不是杂音
    unsafe {
        core::ptr::write_bytes(audio_ring_ptr() as *mut u8, 0, RING_U16 * 2);
    }
    let tx_buf = unsafe { core::slice::from_raw_parts_mut(audio_ring_ptr(), RING_U16) };
    let (sub_a, _sub_b) = sai::split_subblocks(unsafe { sai_peri.clone_unchecked() });
    let mut tx: Sai<'static, SAI1, u16> = Sai::new_asynchronous_with_mclk(
        sub_a,
        unsafe { pe5.clone_unchecked() },
        unsafe { pe6.clone_unchecked() },
        unsafe { pe4.clone_unchecked() },
        unsafe { pe2.clone_unchecked() },
        unsafe { dma_tx.clone_unchecked() },
        tx_buf,
        AudioDmaIrqs,
        sai_config(true),
    );
    let bytes = acquire_bytes();
    let pcm = acquire_pcm();
    let playlist = build_playlist(sd_mutex).await;
    if playlist.count == 0 {
        drop(tx);
        STATE.store(STATE_IDLE, Ordering::Relaxed);
        return;
    }
    TRACK_TOTAL.store(playlist.count as u8, Ordering::Relaxed);
    let mut start_idx = (start_track as usize) % playlist.count;
    if start_last_record {
        if let Some(pos) = playlist.rec_nums[..playlist.count]
            .iter()
            .rposition(|&n| n != 0)
        {
            start_idx = pos;
        }
    }
    let mut ctx = PlayCtx {
        track: start_idx,
        cursor: None,
        wav: None,
        paused: false,
        zeroed: false,
        failed_tries: 0,
    };
    STATE.store(STATE_PLAYING, Ordering::Relaxed);
    LAST_ERR.store(ERR_NONE, Ordering::Relaxed);
    let mut pos_frames = 0u32;
    let mut stop = false;
    while !stop {
        // 处理控制命令
        while let Ok(cmd) = AUDIO_CMD.try_receive() {
            match cmd {
                AudioCmd::TogglePause => {
                    ctx.paused = !ctx.paused;
                    STATE.store(
                        if ctx.paused {
                            STATE_PAUSED
                        } else {
                            STATE_PLAYING
                        },
                        Ordering::Relaxed,
                    );
                    defmt::info!("AUDIO: pause={}", ctx.paused);
                }
                AudioCmd::Stop => {
                    stop = true;
                }
                AudioCmd::NextTrack => {
                    ctx.track = (ctx.track + 1) % playlist.count;
                    ctx.cursor = None;
                    ctx.wav = None;
                    pos_frames = 0;
                    defmt::info!(
                        "AUDIO: next track -> {}/{}",
                        ctx.track as u32 + 1,
                        playlist.count as u32
                    );
                }
                AudioCmd::SetTrack(t) => {
                    ctx.track = (t as usize) % playlist.count;
                    ctx.cursor = None;
                    ctx.wav = None;
                    pos_frames = 0;
                }
                _ => {}
            }
        }
        if stop {
            break;
        }
        if ctx.paused {
            if !ctx.zeroed {
                for s in pcm.iter_mut() {
                    *s = 0;
                }
                ctx.zeroed = true;
            }
            if tx.write(pcm).await.is_err() {
                LAST_ERR.store(ERR_SAI, Ordering::Relaxed);
                break;
            }
            continue;
        }
        ctx.zeroed = false;
        if ctx.cursor.is_none() {
            let path = playlist.path(ctx.track);
            match open_track(sd_mutex, path).await {
                Some((cursor, wav)) => {
                    ctx.failed_tries = 0;
                    TRACK.store(ctx.track as u8, Ordering::Relaxed);
                    TRACK_REC.store(playlist.rec_nums[ctx.track], Ordering::Relaxed);
                    TOTAL_FRAMES.store(wav.data_size / wav.frame_bytes as u32, Ordering::Relaxed);
                    POS_FRAMES.store(0, Ordering::Relaxed);
                    defmt::info!(
                        "AUDIO: play {} track={}/{} ch={} data={}",
                        path,
                        ctx.track as u32 + 1,
                        playlist.count as u32,
                        wav.channels,
                        wav.data_size
                    );
                    ctx.cursor = Some(cursor);
                    ctx.wav = Some(wav);
                    pos_frames = 0;
                }
                None => {
                    LAST_ERR.store(ERR_WAV, Ordering::Relaxed);
                    defmt::warn!("AUDIO: open/wav failed: {}", path);
                    ctx.failed_tries += 1;
                    if ctx.failed_tries >= playlist.count {
                        break;
                    }
                    ctx.track = (ctx.track + 1) % playlist.count;
                    continue;
                }
            }
        }
        let wav = ctx.wav.unwrap();
        let cursor = ctx.cursor.as_mut().unwrap();
        let nbytes;
        {
            let mut sd = sd_mutex.lock().await;
            nbytes = cursor.read(&mut sd, bytes);
        }
        if nbytes == 0 {
            // 当前曲目播放完成，自动切下一曲
            defmt::info!("AUDIO: track {} done", ctx.track);
            ctx.track = (ctx.track + 1) % playlist.count;
            ctx.cursor = None;
            ctx.wav = None;
            continue;
        }
        let samples_out;
        let frames;
        if wav.channels == 2 {
            let n = nbytes / 2;
            for i in 0..n {
                pcm[i] = u16::from_le_bytes([bytes[i * 2], bytes[i * 2 + 1]]);
            }
            samples_out = n;
            frames = (nbytes / wav.frame_bytes as usize) as u32;
        } else {
            let n = nbytes / 2;
            for i in 0..n {
                let v = u16::from_le_bytes([bytes[i * 2], bytes[i * 2 + 1]]);
                pcm[i * 2] = v;
                pcm[i * 2 + 1] = v;
            }
            samples_out = n * 2;
            frames = n as u32;
        }
        if tx.write(&pcm[..samples_out]).await.is_err() {
            LAST_ERR.store(ERR_SAI, Ordering::Relaxed);
            defmt::warn!("AUDIO: SAI tx error");
            break;
        }
        pos_frames = pos_frames.saturating_add(frames);
        POS_FRAMES.store(pos_frames, Ordering::Relaxed);
    }
    drop(tx);
    STATE.store(STATE_IDLE, Ordering::Relaxed);
    POS_FRAMES.store(0, Ordering::Relaxed);
    TOTAL_FRAMES.store(0, Ordering::Relaxed);
    defmt::info!("AUDIO: playback stopped");
}

fn wav_header_44() -> [u8; 44] {
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes());
    h[22..24].copy_from_slice(&2u16.to_le_bytes());
    h[24..28].copy_from_slice(&44_100u32.to_le_bytes());
    h[28..32].copy_from_slice(&176_400u32.to_le_bytes());
    h[32..34].copy_from_slice(&4u16.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h
}

async fn run_recording(
    sai_peri: &Peri<'static, SAI1>,
    pe2: &Peri<'static, PE2>,
    pe3: &Peri<'static, PE3>,
    pe4: &Peri<'static, PE4>,
    pe5: &Peri<'static, PE5>,
    pe6: &Peri<'static, PE6>,
    dma_tx: &Peri<'static, DMA2_CH1>,
    dma_rx: &Peri<'static, DMA2_CH2>,
    sd_mutex: &'static Mutex<CriticalSectionRawMutex, SdCard>,
) {
    // 在 AUDIO 目录下创建 REC###.WAV
    let (mut writer, rec_idx) = {
        let mut sd = sd_mutex.lock().await;
        let Some(fs) = Fat32::mount(&mut sd) else {
            STATE.store(STATE_ERROR, Ordering::Relaxed);
            LAST_ERR.store(ERR_SD, Ordering::Relaxed);
            return;
        };
        let dir_name = match fat32::make_name83(b"AUDIO", b"") {
            Some(n) => n,
            None => return,
        };
        let Some(dir_cluster) = FatFileWriter::ensure_dir(&mut sd, &dir_name) else {
            STATE.store(STATE_ERROR, Ordering::Relaxed);
            LAST_ERR.store(ERR_SD, Ordering::Relaxed);
            defmt::warn!("AUDIO: ensure AUDIO dir failed");
            return;
        };
        let mut found: Option<(FatFileWriter, u8)> = None;
        for n in 1u16..=999 {
            let base = [
                b'R',
                b'E',
                b'C',
                b'0' + ((n / 100) % 10) as u8,
                b'0' + ((n / 10) % 10) as u8,
                b'0' + (n % 10) as u8,
            ];
            let Some(name83) = fat32::make_name83(&base, b"WAV") else {
                continue;
            };
            if let Some(w) = FatFileWriter::create(&fs, &mut sd, dir_cluster, &name83, 2) {
                found = Some((w, n as u8));
                break;
            }
        }
        let Some((mut w, idx)) = found else {
            STATE.store(STATE_ERROR, Ordering::Relaxed);
            LAST_ERR.store(ERR_REC_NAME, Ordering::Relaxed);
            defmt::warn!("AUDIO: no free REC###.WAV name");
            return;
        };
        let hdr = wav_header_44();
        if !w.write(&mut sd, &hdr) || !w.preallocate_first(&mut sd) {
            STATE.store(STATE_ERROR, Ordering::Relaxed);
            LAST_ERR.store(ERR_SD, Ordering::Relaxed);
            return;
        }
        REC_INDEX.store(idx, Ordering::Relaxed);
        REC_BYTES.store(0, Ordering::Relaxed);
        (w, idx)
    };

    // 清零 TX(录音时钟)/RX DMA 缓冲
    unsafe {
        core::ptr::write_bytes(audio_rec_tx_ptr() as *mut u8, 0, REC_TX_RING_U16 * 2);
        core::ptr::write_bytes(audio_ring_ptr() as *mut u8, 0, RING_U16 * 2);
    }
    let tx_buf = unsafe { core::slice::from_raw_parts_mut(audio_rec_tx_ptr(), REC_TX_RING_U16) };
    let rx_buf = unsafe { core::slice::from_raw_parts_mut(audio_ring_ptr(), RING_U16) };
    let (sub_a, sub_b) = sai::split_subblocks(unsafe { sai_peri.clone_unchecked() });
    let mut tx: Sai<'static, SAI1, u16> = Sai::new_asynchronous_with_mclk(
        sub_a,
        unsafe { pe5.clone_unchecked() },
        unsafe { pe6.clone_unchecked() },
        unsafe { pe4.clone_unchecked() },
        unsafe { pe2.clone_unchecked() },
        unsafe { dma_tx.clone_unchecked() },
        tx_buf,
        AudioDmaIrqs,
        sai_config(true),
    );
    let mut rx: Sai<'static, SAI1, u16> = Sai::new_synchronous(
        sub_b,
        unsafe { pe3.clone_unchecked() },
        unsafe { dma_rx.clone_unchecked() },
        rx_buf,
        AudioDmaIrqs,
        sai_config(false),
    );
    if rx.start().is_err() {
        let mut sd = sd_mutex.lock().await;
        let _ = writer.finalize_wav(&mut sd);
        drop(tx);
        drop(rx);
        STATE.store(STATE_ERROR, Ordering::Relaxed);
        LAST_ERR.store(ERR_SAI, Ordering::Relaxed);
        return;
    }
    // SAI Block A 发送全 0 数据提供时钟 (TX 环已清零)
    let zeros = [0u16; 64];
    if tx.write(&zeros).await.is_err() {
        let mut sd = sd_mutex.lock().await;
        let _ = writer.finalize_wav(&mut sd);
        drop(tx);
        drop(rx);
        STATE.store(STATE_ERROR, Ordering::Relaxed);
        LAST_ERR.store(ERR_SAI, Ordering::Relaxed);
        return;
    }
    STATE.store(STATE_RECORDING, Ordering::Relaxed);
    LAST_ERR.store(ERR_NONE, Ordering::Relaxed);
    defmt::info!("AUDIO: recording AUDIO/REC{:03}.WAV", rec_idx as u32);

    let pcm = acquire_pcm();
    let bytes = acquire_bytes();
    let mut stop = false;
    let mut overruns = 0u32;
    let mut peak: i32 = 0;
    let mut first_logged = false;
    while !stop {
        while let Ok(cmd) = AUDIO_CMD.try_receive() {
            match cmd {
                AudioCmd::StopRecord | AudioCmd::Stop => stop = true,
                _ => {}
            }
        }
        if stop {
            break;
        }
        if let Err(e) = rx.read(pcm).await {
            overruns += 1;
            if overruns <= 4 || overruns % 100 == 0 {
                defmt::warn!("AUDIO: SAI rx err {:?} n={}", e, overruns);
            }
            if overruns > 2000 {
                break;
            }
            Timer::after(Duration::from_millis(5)).await;
            continue;
        }
        if !first_logged {
            first_logged = true;
            defmt::info!(
                "AUDIO: first rx samples {} {} {} {}",
                pcm[0] as i16,
                pcm[1] as i16,
                pcm[2] as i16,
                pcm[3] as i16
            );
        }
        for &v in pcm.iter() {
            let a = (v as i16 as i32).abs();
            if a > peak {
                peak = a;
            }
        }
        for i in 0..CHUNK_U16 {
            let b = pcm[i].to_le_bytes();
            bytes[i * 2] = b[0];
            bytes[i * 2 + 1] = b[1];
        }
        let ok = {
            let mut sd = sd_mutex.lock().await;
            writer.write(&mut sd, &bytes[..CHUNK_U16 * 2])
        };
        if !ok {
            LAST_ERR.store(ERR_SD, Ordering::Relaxed);
            defmt::warn!("AUDIO: SD write failed");
            break;
        }
        let data_bytes = writer.file_size.saturating_sub(44);
        REC_BYTES.store(data_bytes, Ordering::Relaxed);
        // 最长 120 秒，避免无人值守写满 TF 卡
        if data_bytes >= 176_400 * 120 {
            defmt::info!("AUDIO: record 120s limit reached");
            break;
        }
    }
    let ok = {
        let mut sd = sd_mutex.lock().await;
        writer.finalize_wav(&mut sd)
    };
    drop(tx);
    drop(rx);
    let data_bytes = writer.file_size.saturating_sub(44);
    if ok {
        REC_BYTES.store(data_bytes, Ordering::Relaxed);
        STATE.store(STATE_SAVED, Ordering::Relaxed);
        defmt::info!(
            "AUDIO: saved AUDIO/REC{:03}.WAV bytes={} overruns={} peak={}",
            rec_idx as u32,
            data_bytes,
            overruns,
            peak as u32
        );
    } else {
        STATE.store(STATE_ERROR, Ordering::Relaxed);
        LAST_ERR.store(ERR_SD, Ordering::Relaxed);
        defmt::warn!("AUDIO: finalize WAV failed");
    }
}

#[embassy_executor::task]
pub async fn audio_task(
    sai_peri: Peri<'static, SAI1>,
    pe2: Peri<'static, PE2>,
    pe3: Peri<'static, PE3>,
    pe4: Peri<'static, PE4>,
    pe5: Peri<'static, PE5>,
    pe6: Peri<'static, PE6>,
    dma_tx: Peri<'static, DMA2_CH1>,
    dma_rx: Peri<'static, DMA2_CH2>,
    sd_mutex: &'static Mutex<CriticalSectionRawMutex, SdCard>,
) {
    // 清零音频 chunk / pcm 临时缓冲 (静态缓冲位于链接器管理的 RAM2 .ram2 段)
    unsafe {
        core::ptr::write_bytes(audio_chunk_ptr(), 0, CHUNK_BYTES);
        core::ptr::write_bytes(audio_pcm_ptr() as *mut u8, 0, CHUNK_U16 * 2);
    }
    STATE.store(STATE_IDLE, Ordering::Relaxed);
    loop {
        match AUDIO_CMD.receive().await {
            AudioCmd::StartPlay(track) => {
                run_playback(
                    &sai_peri, &pe2, &pe4, &pe5, &pe6, &dma_tx, sd_mutex, track, false,
                )
                .await;
            }
            AudioCmd::StartPlayLastRecord => {
                run_playback(
                    &sai_peri, &pe2, &pe4, &pe5, &pe6, &dma_tx, sd_mutex, 0, true,
                )
                .await;
            }
            AudioCmd::StartRecord => {
                run_recording(
                    &sai_peri, &pe2, &pe3, &pe4, &pe5, &pe6, &dma_tx, &dma_rx, sd_mutex,
                )
                .await;
            }
            _ => {}
        }
    }
}
