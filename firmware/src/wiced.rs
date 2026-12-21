#![allow(dead_code)]
#![allow(non_snake_case)]
#![allow(unsafe_op_in_unsafe_fn)]

extern crate alloc;

// AP6181 (BCM43362) WICED WiFi 驱动集成层
//
// 链接闭源预编译库 vendor/libwifi_6181_0.2.5_armcm4_gcc.a (原 RT-Thread 适配版),
// 并在 Rust 侧实现它所需的外部符号:
//   - RT-Thread 内核原语 (rt_malloc/rt_sem/rt_mq/rt_thread) -> 单栈协作式 shim
//   - RT-Thread SDIO 框架 (sdio_io_rw_direct/extended_block/...) -> embassy SDMMC SDIO
//   - lwIP pbuf 最小实现
//   - RT-Thread WLAN 框架回调 (rt_wlan_dev_register/report_data/...)
//   - wifi_image 固件从 W25Q128 (0x180000) 读取
//
// 线程模型: WICED 的 "WWD" 线程不会真正创建; 在信号量等待/延时/主循环中
// 调用导出的 wwd_thread_poll_all() 协作泵驱动 SDPCM 收发.

use core::cell::UnsafeCell;
use core::ffi::{c_char, c_int, c_void};
use core::future::Future;
use core::pin::pin;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU8, AtomicU32, Ordering};
use core::task::{Context, Poll, Waker};

use aligned::{A4, Aligned};
use alloc::alloc::{Layout, alloc, dealloc};
use embassy_stm32::sdmmc::sdio::SerialDataInterface;
use embassy_stm32::sdmmc::{Error as SdmmcError, Sdmmc};
use embassy_stm32::time::Hertz;
use embassy_time::{Duration, Instant, Timer};

use crate::w25q128;

pub const WIFI_IMG_SIZE: u32 = 212500;
pub const WIFI_IMG_FLASH_ADDR: u32 = 0x180000;

// ---------------------------------------------------------------------------
// 全局堆分配器 (embedded-alloc LLFF)
// ---------------------------------------------------------------------------
#[global_allocator]
static HEAP_ALLOCATOR: embedded_alloc::LlffHeap = embedded_alloc::LlffHeap::empty();

const HEAP_SIZE: usize = 48 * 1024;
static mut HEAP_MEM: [u8; HEAP_SIZE] = [0; HEAP_SIZE];

pub fn init_heap() {
    unsafe {
        HEAP_ALLOCATOR.init(core::ptr::addr_of_mut!(HEAP_MEM) as usize, HEAP_SIZE);
    }
}

const ALLOC_HDR: usize = 8;

unsafe fn raw_alloc(size: usize) -> *mut u8 {
    let total = (size + ALLOC_HDR).max(16);
    let layout = match Layout::from_size_align(total, 8) {
        Ok(l) => l,
        Err(_) => return ptr::null_mut(),
    };
    let base = alloc(layout);
    if base.is_null() {
        return ptr::null_mut();
    }
    *(base as *mut usize) = total;
    base.add(ALLOC_HDR)
}

unsafe fn raw_free(p: *mut u8) {
    if p.is_null() {
        return;
    }
    let base = p.sub(ALLOC_HDR);
    let total = *(base as *const usize);
    if let Ok(layout) = Layout::from_size_align(total, 8) {
        dealloc(base, layout);
    }
}

// ---------------------------------------------------------------------------
// 简单 Sync 包装, 单核单上下文使用
// ---------------------------------------------------------------------------
struct Global<T>(UnsafeCell<T>);
unsafe impl<T> Sync for Global<T> {}

// ---------------------------------------------------------------------------
// 外部符号 (来自 libwifi_6181.a)
// ---------------------------------------------------------------------------
unsafe extern "C" {
    fn wifi_hw_init() -> c_int;
    fn wwd_thread_poll_all() -> c_int;
    fn host_platform_sdio_transfer(
        rw: c_int,
        func: c_int,
        addr: u32,
        len: u32,
        buf: *mut u8,
        timeout: c_int,
    ) -> c_int;
    fn wwd_bus_read_backplane_value(addr: u32, size: u32, buf: *mut u8) -> c_int;
    fn wwd_bus_write_backplane_value(addr: u32, size: u32, val: u32) -> c_int;
}

pub fn debug_read_chip_mem(addr: u32, buf: &mut [u8]) -> c_int {
    unsafe { wwd_bus_read_backplane_value(addr, buf.len() as u32, buf.as_mut_ptr()) }
}

pub fn debug_write_chip_mem32(addr: u32, val: u32) -> c_int {
    unsafe { wwd_bus_write_backplane_value(addr, 4, val) }
}

/// 诊断: 通过 WICED 的 SDIO 传输读取 function 1 backplane 地址
pub fn debug_read_backplane(addr: u32, buf: &mut [u8]) -> c_int {
    unsafe { host_platform_sdio_transfer(0, 1, addr, buf.len() as u32, buf.as_mut_ptr(), 0) }
}

pub fn debug_write_backplane(addr: u32, buf: &[u8]) -> c_int {
    unsafe { host_platform_sdio_transfer(1, 1, addr, buf.len() as u32, buf.as_ptr() as *mut u8, 0) }
}

// ---------------------------------------------------------------------------
// 时间工具
// ---------------------------------------------------------------------------
#[inline]
fn now_ms() -> u32 {
    let ticks = Instant::now().as_ticks();
    (ticks / (embassy_time::TICK_HZ / 1000)) as u32
}

fn delay_ms_blocking(ms: u32) {
    let target = now_ms().wrapping_add(ms);
    while (now_ms().wrapping_sub(target) as i32) < 0 {
        pump();
        core::hint::spin_loop();
    }
}

// ---------------------------------------------------------------------------
// 单栈协作泵: 驱动 WWD 线程工作 (收发 SDPCM 帧)
// ---------------------------------------------------------------------------
static PUMP_ENABLED: AtomicBool = AtomicBool::new(false);
static IN_PUMP: AtomicBool = AtomicBool::new(false);

pub fn pump() {
    if !PUMP_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    if IN_PUMP.swap(true, Ordering::AcqRel) {
        return;
    }
    unsafe {
        wwd_thread_poll_all();
    }
    crate::wwdg_pet();
    IN_PUMP.store(false, Ordering::Release);
}

// ---------------------------------------------------------------------------
// SDIO 主机适配 (基于 embassy Sdmmc SDIO)
// ---------------------------------------------------------------------------
struct SdioBuf(UnsafeCell<Aligned<A4, [u8; 512]>>);
unsafe impl Sync for SdioBuf {}
static SDIO_BUF: SdioBuf = SdioBuf(UnsafeCell::new(Aligned([0u8; 512])));
static SDIO_IFACE: Global<Option<SerialDataInterface<'static, 'static>>> =
    Global(UnsafeCell::new(None));

fn sdio_iface() -> &'static mut SerialDataInterface<'static, 'static> {
    unsafe {
        (*SDIO_IFACE.0.get())
            .as_mut()
            .expect("SDIO not initialized")
    }
}

/// 在同步上下文里忙轮询一个 future (SDIO 操作只依赖寄存器/中断标志)
fn block_on<F: Future>(fut: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut fut = pin!(fut);
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
        core::hint::spin_loop();
    }
}

fn cmd52_sync(arg: u32) -> Result<u16, ()> {
    let iface = sdio_iface();
    block_on(iface.cmd52(arg)).map_err(|_| ())
}

macro_rules! sdio_clear_flags {
    ($regs:expr) => {
        $regs.icr().write(|w| {
            w.set_ccrcfailc(true);
            w.set_dcrcfailc(true);
            w.set_ctimeoutc(true);
            w.set_dtimeoutc(true);
            w.set_txunderrc(true);
            w.set_rxoverrc(true);
            w.set_cmdrendc(true);
            w.set_cmdsentc(true);
            w.set_dataendc(true);
            w.set_stbiterrc(true);
            w.set_dbckendc(true);
        });
    };
}

macro_rules! sdio_send_cmd53 {
    ($regs:expr, $arg:expr) => {{
        let arg = $arg;
        $regs.argr().write(|w| w.set_cmdarg(arg));
        $regs.cmdr().write(|w| {
            w.set_waitint(false);
            w.set_waitresp(1); // short response R5
            w.set_cmdindex(53);
            w.set_cpsmen(true);
        });
        let mut status;
        loop {
            status = $regs.star().read();
            if status.ctimeout() || status.ccrcfail() || status.cmdrend() {
                break;
            }
        }
        if status.ctimeout() || status.ccrcfail() {
            defmt::error!("cmd53 cmd fail star={=u32:#x} arg={=u32:#x}", status.0, arg);
            Err(())
        } else {
            let resp = $regs.respr(0).read().cardstatus();
            if (resp & ((1 << 11) | (1 << 9) | (1 << 8))) != 0 {
                defmt::error!("cmd53 R5 err resp={=u32:#x} arg={=u32:#x}", resp, arg);
                Err(())
            } else {
                Ok(())
            }
        }
    }};
}

/// CMD53 写 (SDIO byte/multibyte 模式, CPU FIFO 轮询)
/// STM32 SDMMC v1 的 SDIO 写关键点:
/// - 必须先发 CMD53 并等待 CMDREND, 再置 DTEN 启动 DPSM (否则 TX FIFO 未使能, 写入被丢弃)
/// - SDIO 模式必须置 DCTRL.SDIOEN=1 且 DTMODE=1 (SDIO multibyte), 否则误入 MMC stream 模式
/// - 写期间降低 SD 时钟并用轮询持续喂 32-word FIFO, 直到全部数据写完
fn cmd53_write_sync(arg: u32, data: &[u8]) -> Result<(), ()> {
    let n = data.len();
    if n == 0 || n > 512 {
        return Err(());
    }
    let regs = embassy_stm32::pac::SDMMC1;

    for _ in 0..2_000_000 {
        let s = regs.star().read();
        if !s.cmdact() && !s.txact() && !s.rxact() {
            break;
        }
    }
    sdio_clear_flags!(regs);

    let saved_div = regs.clkcr().read().clkdiv();
    regs.clkcr().modify(|w| w.set_clkdiv(98)); // 40MHz/(98+2)=400kHz

    let result = (|| -> Result<(), ()> {
        regs.dtimer().write(|w| w.set_datatime(10_000_000));
        regs.dlenr().write(|w| w.set_datalength(n as u32));
        regs.dctrl().write(|w| {
            w.set_sdioen(true);
            w.set_dtmode(true); // SDIO multibyte (byte mode CMD53)
            w.set_dtdir(false);
            w.set_dmaen(false);
            w.set_dblocksize(0);
            w.set_dten(false);
        });

        sdio_send_cmd53!(regs, arg)?;

        // CMDREND 之后才使能 DPSM; Wait_S 会等待 TX FIFO 有数据
        regs.dctrl().modify(|w| w.set_dten(true));
        for _ in 0..100_000 {
            if regs.star().read().txact() {
                break;
            }
        }

        let words = (n + 3) / 4;
        let word_at = |idx: usize| -> u32 {
            let i = idx * 4;
            let mut b = [0u8; 4];
            let m = (n - i).min(4);
            b[..m].copy_from_slice(&data[i..i + m]);
            u32::from_le_bytes(b)
        };

        let mut sent = 0usize;
        let mut done = false;
        for _ in 0..100_000_000 {
            let status = regs.star().read();
            if status.txunderr() || status.dtimeout() || status.dcrcfail() || status.stbiterr() {
                break;
            }
            if sent < words {
                if !status.txfifof() {
                    regs.fifor().write(|w| w.set_fifodata(word_at(sent)));
                    sent += 1;
                }
            } else if (status.dataend() || status.dbckend()) && !status.txact() {
                done = true;
                break;
            }
        }
        if !done || sent != words {
            defmt::error!(
                "cmd53w data fail star={=u32:#x} sent={}/{} n={} arg={=u32:#x}",
                regs.star().read().0,
                sent,
                words,
                n,
                arg
            );
            return Err(());
        }
        Ok(())
    })();

    regs.dctrl().modify(|w| w.set_dten(false));
    for _ in 0..1_000_000 {
        let s = regs.star().read();
        if !s.cmdact() && !s.txact() && !s.rxact() {
            break;
        }
    }
    sdio_clear_flags!(regs);
    regs.clkcr().modify(|w| w.set_clkdiv(saved_div));
    result
}

/// CMD53 读 (SDIO byte/multibyte 模式, CPU FIFO 轮询)
/// 读操作在发命令前置 DTEN (Wait_R 等卡发 start bit), 然后从 32-word RX FIFO 取数
fn cmd53_read_sync(arg: u32, data: &mut [u8]) -> Result<(), ()> {
    let n = data.len();
    if n == 0 || n > 512 {
        return Err(());
    }
    let regs = embassy_stm32::pac::SDMMC1;

    for _ in 0..2_000_000 {
        let s = regs.star().read();
        if !s.cmdact() && !s.txact() && !s.rxact() {
            break;
        }
    }
    sdio_clear_flags!(regs);

    let saved_div = regs.clkcr().read().clkdiv();
    regs.clkcr().modify(|w| w.set_clkdiv(98)); // 400kHz

    let result = (|| -> Result<(), ()> {
        regs.dtimer().write(|w| w.set_datatime(10_000_000));
        regs.dlenr().write(|w| w.set_datalength(n as u32));
        regs.dctrl().write(|w| {
            w.set_sdioen(true);
            w.set_dtmode(true);
            w.set_dtdir(true);
            w.set_dmaen(false);
            w.set_dblocksize(0);
            w.set_dten(true);
        });

        sdio_send_cmd53!(regs, arg)?;

        let words = (n + 3) / 4;
        let mut got = 0usize;
        let mut done = false;
        for _ in 0..100_000_000 {
            let status = regs.star().read();
            if status.rxoverr() || status.dtimeout() || status.dcrcfail() || status.stbiterr() {
                break;
            }
            if status.rxdavl() && got < words {
                let w = regs.fifor().read().fifodata();
                let bytes = w.to_le_bytes();
                let off = got * 4;
                let m = (n - off).min(4);
                data[off..off + m].copy_from_slice(&bytes[..m]);
                got += 1;
            } else if got >= words && (status.dataend() || status.dbckend()) && !status.rxact() {
                done = true;
                break;
            }
        }
        if !done || got != words {
            defmt::error!(
                "cmd53r data fail star={=u32:#x} got={}/{} n={} arg={=u32:#x}",
                regs.star().read().0,
                got,
                words,
                n,
                arg
            );
            return Err(());
        }
        Ok(())
    })();

    regs.dctrl().modify(|w| w.set_dten(false));
    for _ in 0..1_000_000 {
        let s = regs.star().read();
        if !s.cmdact() && !s.txact() && !s.rxact() {
            break;
        }
    }
    sdio_clear_flags!(regs);
    regs.clkcr().modify(|w| w.set_clkdiv(saved_div));
    result
}

// 合成的 RT-Thread SDIO 结构
#[repr(C)]
struct RtSdioFunction {
    card: *mut WicedCard,
    irq_handler: *mut c_void,
    num: u8,
    func_code: u8,
    manufacturer: u16,
    product: u16,
    max_blk_size: u32,
    cur_blk_size: u32,
    enable_timeout_val: u32,
    tuples: *mut c_void,
    priv_: *mut c_void,
}

#[repr(C)]
struct WicedCard {
    host: *mut c_void,
    _pad0: [u8; 120],
    funcs: [*mut RtSdioFunction; 8],
}

#[repr(C)]
struct RtSdioDeviceId {
    func_code: u8,
    manufacturer: u16,
    product: u16,
}

#[repr(C)]
struct RtSdioDriver {
    name: *const c_char,
    probe: Option<extern "C" fn(*mut WicedCard) -> c_int>,
    remove: Option<extern "C" fn(*mut WicedCard) -> c_int>,
    id: *const RtSdioDeviceId,
}

static SDIO_CARD: AtomicPtr<WicedCard> = AtomicPtr::new(ptr::null_mut());

/// SDIO 初始化: 枚举 AP6181 -> 4-bit/20MHz, 并构造合成 card/func 结构供 WICED 使用
pub async fn init_sdio(sdmmc: &'static mut Sdmmc<'static>) -> Result<(u8, u8), SdmmcError> {
    let mut iface = SerialDataInterface::new(sdmmc, Hertz(400_000)).await?;
    Timer::after(Duration::from_millis(10)).await;

    // 读 CCCR 0x00 (版本) 和 0x07 (Bus Interface)
    let cccr = iface.cmd52(0).await? as u8;
    let bus_if = iface.cmd52(0x07u32 << 9).await? as u8;
    // 使能 4-bit 总线
    iface
        .cmd52((1u32 << 31) | (0x07u32 << 9) | ((bus_if | 0x02) as u32))
        .await?;
    // 读 CCCR 0x13 (Speed) 并使能 High-Speed
    let speed = iface.cmd52(0x13u32 << 9).await? as u8;
    if speed & 0x01 != 0 {
        iface
            .cmd52((1u32 << 31) | (0x13u32 << 9) | ((speed | 0x02) as u32))
            .await?;
    }
    iface.set_bus_to_high_speed(Hertz(20_000_000))?;
    Timer::after(Duration::from_millis(5)).await;

    // 读 FBR1 标准接口码 (fn0 地址空间 0x100)
    let fbr1 = iface.cmd52(0x100u32 << 9).await? as u8;

    unsafe {
        *SDIO_IFACE.0.get() = Some(iface);
    }

    // 构造合成 rt_mmcsd_card / rt_sdio_function (通过堆泄漏获得 'static 地址)
    build_fake_sdio();
    Ok((cccr, fbr1))
}

fn build_fake_sdio() {
    let funcs: &'static mut [RtSdioFunction; 8] =
        alloc::boxed::Box::leak(alloc::boxed::Box::new([
            RtSdioFunction {
                card: ptr::null_mut(),
                irq_handler: ptr::null_mut(),
                num: 0,
                func_code: 0,
                manufacturer: 0,
                product: 0,
                max_blk_size: 64,
                cur_blk_size: 64,
                enable_timeout_val: 1000,
                tuples: ptr::null_mut(),
                priv_: ptr::null_mut(),
            },
            RtSdioFunction {
                card: ptr::null_mut(),
                irq_handler: ptr::null_mut(),
                num: 1,
                func_code: 0,
                manufacturer: 0,
                product: 0,
                max_blk_size: 64,
                cur_blk_size: 64,
                enable_timeout_val: 1000,
                tuples: ptr::null_mut(),
                priv_: ptr::null_mut(),
            },
            RtSdioFunction {
                card: ptr::null_mut(),
                irq_handler: ptr::null_mut(),
                num: 2,
                func_code: 0,
                manufacturer: 0,
                product: 0,
                max_blk_size: 64,
                cur_blk_size: 64,
                enable_timeout_val: 1000,
                tuples: ptr::null_mut(),
                priv_: ptr::null_mut(),
            },
            RtSdioFunction::zero(3),
            RtSdioFunction::zero(4),
            RtSdioFunction::zero(5),
            RtSdioFunction::zero(6),
            RtSdioFunction::zero(7),
        ]));

    let card: &'static mut WicedCard = alloc::boxed::Box::leak(alloc::boxed::Box::new(WicedCard {
        host: ptr::null_mut(),
        _pad0: [0u8; 120],
        funcs: [
            &mut funcs[0] as *mut RtSdioFunction,
            &mut funcs[1] as *mut RtSdioFunction,
            &mut funcs[2] as *mut RtSdioFunction,
            &mut funcs[3] as *mut RtSdioFunction,
            &mut funcs[4] as *mut RtSdioFunction,
            &mut funcs[5] as *mut RtSdioFunction,
            &mut funcs[6] as *mut RtSdioFunction,
            &mut funcs[7] as *mut RtSdioFunction,
        ],
    }));
    for f in funcs.iter_mut() {
        f.card = card as *mut WicedCard;
    }
    SDIO_CARD.store(card as *mut WicedCard, Ordering::Release);
}

impl RtSdioFunction {
    const fn zero(num: u8) -> Self {
        Self {
            card: ptr::null_mut(),
            irq_handler: ptr::null_mut(),
            num,
            func_code: 0,
            manufacturer: 0,
            product: 0,
            max_blk_size: 64,
            cur_blk_size: 64,
            enable_timeout_val: 1000,
            tuples: ptr::null_mut(),
            priv_: ptr::null_mut(),
        }
    }
}

// --- SDIO 框架符号 (RT-Thread 侧) ---

#[unsafe(no_mangle)]
extern "C" fn sdio_register_driver(driver: *mut RtSdioDriver) -> c_int {
    if driver.is_null() {
        return -1;
    }
    let d = unsafe { &*driver };
    let card = SDIO_CARD.load(Ordering::Acquire);
    if !card.is_null() {
        if let Some(probe) = d.probe {
            let r = probe(card);
            if r != 0 {
                return r;
            }
        }
    }
    0
}

#[unsafe(no_mangle)]
extern "C" fn sdio_io_rw_direct(
    _card: *mut WicedCard,
    rw: c_int,
    func: u32,
    reg_addr: u32,
    pdata: *mut u8,
    raw: u8,
) -> c_int {
    if pdata.is_null() {
        return -1;
    }
    let data = if rw != 0 { unsafe { *pdata as u32 } } else { 0 };
    let arg = (if rw != 0 { 1u32 << 31 } else { 0 })
        | ((func & 7) << 28)
        | (if raw != 0 { 1u32 << 27 } else { 0 })
        | ((reg_addr & 0x1ffff) << 9)
        | (data & 0xff);
    match cmd52_sync(arg) {
        Ok(resp) => {
            // R5 flags: bit11 error, bit9 function number, bit8 out of range
            if (resp & (1 << 11)) != 0 || (resp & (1 << 9)) != 0 || (resp & (1 << 8)) != 0 {
                return -5;
            }
            if rw == 0 || raw != 0 {
                unsafe {
                    *pdata = (resp & 0xff) as u8;
                }
            }
            0
        }
        Err(_) => {
            defmt::error!(
                "sdio cmd52 timeout: fn={} rw={} reg={=u32:#x}",
                func,
                rw,
                reg_addr
            );
            -5
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn sdio_io_rw_extended_block(
    func: *mut RtSdioFunction,
    rw: c_int,
    addr: u32,
    op_code: c_int,
    buf: *mut u8,
    len: u32,
) -> c_int {
    if func.is_null() || buf.is_null() {
        return -1;
    }
    let func_num = unsafe { (*func).num as u32 };
    let mut off: u32 = 0;
    while off < len {
        // 函数 1 (backplane) 块大小 64; 函数 2 (WLAN 数据帧) 单次最多 512 字节
        let limit = if func_num == 1 { 64 } else { 512 };
        let chunk = (len - off).min(limit);
        let count = if chunk == 512 { 0 } else { chunk };
        let arg = (if rw != 0 { 1u32 << 31 } else { 0 })
            | ((func_num & 7) << 28)
            | (if op_code != 0 { 1u32 << 26 } else { 0 })
            | ((addr.wrapping_add(off) & 0x1ffff) << 9)
            | (count & 0x1ff);
        let slice =
            unsafe { core::slice::from_raw_parts_mut(buf.add(off as usize), chunk as usize) };
        let r = if rw != 0 {
            cmd53_write_sync(arg, slice)
        } else {
            cmd53_read_sync(arg, slice)
        };
        if r.is_err() {
            defmt::error!(
                "sdio ext fail: fn={} rw={} addr={=u32:#x} chunk={}",
                func_num,
                rw,
                addr.wrapping_add(off),
                chunk
            );
            return -5;
        }
        off += chunk;
    }
    0
}

#[unsafe(no_mangle)]
extern "C" fn sdio_set_block_size(func: *mut RtSdioFunction, blksize: u32) -> c_int {
    if func.is_null() {
        return -1;
    }
    let f = unsafe { &mut *func };
    // 写 FBR 块大小寄存器 (通过 fn0 地址空间, 与 RT-Thread 一致)
    let base = (f.num as u32) * 0x100 + 0x10;
    let mut lo = (blksize & 0xff) as u8;
    let mut hi = ((blksize >> 8) & 0xff) as u8;
    let r1 = sdio_io_rw_direct(ptr::null_mut(), 1, 0, base, &mut lo as *mut u8, 0);
    let r2 = sdio_io_rw_direct(ptr::null_mut(), 1, 0, base + 1, &mut hi as *mut u8, 0);
    if r1 != 0 || r2 != 0 {
        return -1;
    }
    f.cur_blk_size = blksize;
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn mmcsd_set_bus_width(_host: *mut c_void, _width: u32) {
    // 主机已经在 init_sdio 中切到 4-bit
}

// ---------------------------------------------------------------------------
// lwIP pbuf 最小实现
// ---------------------------------------------------------------------------
#[repr(C)]
pub struct Pbuf {
    next: *mut Pbuf,
    payload: *mut u8,
    tot_len: u16,
    len: u16,
    type_: u8,
    flags: u8,
    ref_: u16,
}

const PBUF_HDR_LEN: usize = 16;

#[unsafe(no_mangle)]
pub extern "C" fn pbuf_alloc(layer: u8, length: u16, type_: u8) -> *mut Pbuf {
    // pbuf_layer: 0 TRANSPORT, 1 IP, 2 LINK, 3 RAW_TX, 4 RAW
    let offset: usize = match layer {
        0 => 14 + 20 + 20,
        1 => 14 + 20,
        2 => 14,
        3 => 0,
        _ => 0,
    };
    let total = PBUF_HDR_LEN + offset + length as usize;
    let base = unsafe { raw_alloc(total) };
    if base.is_null() {
        return ptr::null_mut();
    }
    let p = base as *mut Pbuf;
    unsafe {
        (*p).next = ptr::null_mut();
        (*p).payload = base.add(PBUF_HDR_LEN + offset);
        (*p).tot_len = length;
        (*p).len = length;
        (*p).type_ = type_;
        (*p).flags = 0;
        (*p).ref_ = 1;
    }
    p
}

#[unsafe(no_mangle)]
pub extern "C" fn pbuf_free(p: *mut Pbuf) -> u8 {
    let mut cur = p;
    while !cur.is_null() {
        unsafe {
            let next = (*cur).next;
            if (*cur).ref_ > 1 {
                (*cur).ref_ -= 1;
                return 0;
            }
            raw_free(cur as *mut u8);
            cur = next;
        }
    }
    1
}

#[unsafe(no_mangle)]
pub extern "C" fn pbuf_header(p: *mut Pbuf, header_size_increment: i16) -> u8 {
    if p.is_null() || header_size_increment == 0 {
        return 0;
    }
    let inc = header_size_increment as i32;
    unsafe {
        if inc < 0 && ((-inc) as u16 as u32) > (*p).len as u32 {
            return 1;
        }
        if (*p).type_ == 0 || (*p).type_ == 3 {
            let new_payload = ((*p).payload as isize - inc as isize) as *mut u8;
            if new_payload < (p as *mut u8).add(PBUF_HDR_LEN) {
                return 1;
            }
            (*p).payload = new_payload;
        } else if inc < 0 {
            (*p).payload = ((*p).payload as isize - inc as isize) as *mut u8;
        } else {
            return 1;
        }
        (*p).len = ((*p).len as i32 + inc) as u16;
        (*p).tot_len = ((*p).tot_len as i32 + inc) as u16;
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn pbuf_copy(dest: *mut Pbuf, src: *mut Pbuf) -> u8 {
    if dest.is_null() || src.is_null() {
        return 1;
    }
    unsafe {
        let mut s = src;
        let mut d = dest;
        let mut d_off: usize = 0;
        while !s.is_null() {
            let s_len = (*s).len as usize;
            let mut s_off: usize = 0;
            while s_off < s_len {
                if d.is_null() {
                    return 1;
                }
                let d_len = (*d).len as usize;
                if d_off >= d_len {
                    d = (*d).next;
                    d_off = 0;
                    continue;
                }
                let n = (s_len - s_off).min(d_len - d_off);
                ptr::copy_nonoverlapping((*s).payload.add(s_off), (*d).payload.add(d_off), n);
                s_off += n;
                d_off += n;
            }
            s = (*s).next;
        }
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn lwip_htons(x: u16) -> u16 {
    x.swap_bytes()
}

// ---------------------------------------------------------------------------
// RT-Thread 基础库函数
// ---------------------------------------------------------------------------
#[inline]
unsafe fn cstr_len(p: *const c_char) -> usize {
    if p.is_null() {
        return 0;
    }
    let mut n = 0;
    while *p.add(n) != 0 {
        n += 1;
    }
    n
}

unsafe fn cstr_eq(p: *const c_char, s: &str) -> bool {
    if p.is_null() {
        return false;
    }
    let b = s.as_bytes();
    for (i, &c) in b.iter().enumerate() {
        if *p.add(i) as u8 != c {
            return false;
        }
    }
    *p.add(b.len()) == 0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strlen(s: *const u8) -> usize {
    unsafe { cstr_len(s as *const c_char) }
}

#[unsafe(no_mangle)]
pub extern "C" fn strncpy(dest: *mut c_char, src: *const c_char, n: usize) -> *mut c_char {
    unsafe {
        let mut i = 0;
        while i < n {
            let c = *src.add(i);
            *dest.add(i) = c;
            if c == 0 {
                // lwIP/glibc 语义: 剩余字节补 0
                let mut j = i + 1;
                while j < n {
                    *dest.add(j) = 0;
                    j += 1;
                }
                break;
            }
            i += 1;
        }
    }
    dest
}

#[unsafe(no_mangle)]
pub extern "C" fn atoi(s: *const c_char) -> c_int {
    unsafe {
        let mut p = s;
        while *p == b' ' as c_char || *p == b'\t' as c_char {
            p = p.add(1);
        }
        let mut neg = false;
        if *p == b'-' as c_char {
            neg = true;
            p = p.add(1);
        } else if *p == b'+' as c_char {
            p = p.add(1);
        }
        let mut v: i32 = 0;
        while *p >= b'0' as c_char && *p <= b'9' as c_char {
            v = v * 10 + (*p - b'0' as c_char) as i32;
            p = p.add(1);
        }
        if neg { -v } else { v }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_malloc(size: usize) -> *mut u8 {
    unsafe { raw_alloc(size) }
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_free(p: *mut u8) {
    unsafe { raw_free(p) }
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_memcpy(dst: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    unsafe {
        ptr::copy_nonoverlapping(src, dst, n);
    }
    dst
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_memset(dst: *mut u8, c: c_int, n: usize) -> *mut u8 {
    unsafe {
        ptr::write_bytes(dst, c as u8, n);
    }
    dst
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_strcmp(a: *const c_char, b: *const c_char) -> c_int {
    unsafe {
        let mut i = 0;
        loop {
            let ca = *a.add(i) as u8;
            let cb = *b.add(i) as u8;
            if ca != cb {
                return ca as c_int - cb as c_int;
            }
            if ca == 0 {
                return 0;
            }
            i += 1;
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_strdup(s: *const c_char) -> *mut c_char {
    unsafe {
        let n = cstr_len(s);
        let p = raw_alloc(n + 1) as *mut c_char;
        if p.is_null() {
            return ptr::null_mut();
        }
        ptr::copy_nonoverlapping(s, p, n);
        *p.add(n) = 0;
        p
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_tick_get() -> u32 {
    now_ms()
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_tick_from_millisecond(ms: i32) -> i32 {
    if ms < 0 { 0xFFFF_FFFFu32 as i32 } else { ms }
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_thread_delay(ticks: u32) {
    delay_ms_blocking(ticks);
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_thread_mdelay(ms: i32) {
    if ms > 0 {
        delay_ms_blocking(ms as u32);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_thread_create(
    name: *const c_char,
    entry: *mut c_void,
    param: *mut c_void,
    stack_size: u32,
    priority: u8,
    tick: u32,
) -> *mut c_void {
    static DUMMY_THREAD: AtomicU32 = AtomicU32::new(0);
    unsafe {
        if cstr_eq(name, "WWD") {
            // wwd_thread_init 已完成 sdpcm 初始化, 此后允许泵驱动
            PUMP_ENABLED.store(true, Ordering::Release);
        }
        let _ = (entry, param, stack_size, priority, tick);
    }
    &DUMMY_THREAD as *const AtomicU32 as *mut c_void
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_thread_startup(_thread: *mut c_void) -> c_int {
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_thread_delete(_thread: *mut c_void) -> c_int {
    0
}

// ---------------------------------------------------------------------------
// 信号量
// ---------------------------------------------------------------------------
struct Sem {
    used: AtomicBool,
    count: AtomicI32,
}

impl Sem {
    const fn new() -> Self {
        Self {
            used: AtomicBool::new(false),
            count: AtomicI32::new(0),
        }
    }
}

const MAX_SEM: usize = 16;
static SEMS: [Sem; MAX_SEM] = [const { Sem::new() }; MAX_SEM];

#[unsafe(no_mangle)]
pub extern "C" fn rt_sem_create(_name: *const c_char, value: u32) -> *mut c_void {
    for s in SEMS.iter() {
        if !s.used.swap(true, Ordering::AcqRel) {
            s.count.store(value as i32, Ordering::Release);
            return s as *const Sem as *mut c_void;
        }
    }
    ptr::null_mut()
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_sem_delete(sem: *mut c_void) -> c_int {
    if sem.is_null() {
        return -1;
    }
    let s = unsafe { &*(sem as *const Sem) };
    s.used.store(false, Ordering::Release);
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_sem_take(sem: *mut c_void, timeout: i32) -> c_int {
    if sem.is_null() {
        return -1;
    }
    let s = unsafe { &*(sem as *const Sem) };
    let start = now_ms();
    loop {
        let c = s.count.load(Ordering::Acquire);
        if c > 0 {
            if s.count
                .compare_exchange(c, c - 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return 0;
            }
            continue;
        }
        if timeout == 0 {
            return -2;
        }
        if timeout > 0 && now_ms().wrapping_sub(start) >= timeout as u32 {
            return -2;
        }
        pump();
        core::hint::spin_loop();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_sem_release(sem: *mut c_void) -> c_int {
    if sem.is_null() {
        return -1;
    }
    let s = unsafe { &*(sem as *const Sem) };
    s.count.fetch_add(1, Ordering::AcqRel);
    0
}

// ---------------------------------------------------------------------------
// 消息队列
// ---------------------------------------------------------------------------
struct Mq {
    used: AtomicBool,
    buf: *mut u8,
    msg_size: usize,
    max_msgs: usize,
    head: usize,
    tail: usize,
    count: usize,
}

const MAX_MQ: usize = 8;
// 消息队列池表, 保持每个元素单行便于核对模板参数
#[rustfmt::skip]
static MQS: Global<[Mq; MAX_MQ]> = Global(UnsafeCell::new([
    Mq { used: AtomicBool::new(false), buf: ptr::null_mut(), msg_size: 0, max_msgs: 0, head: 0, tail: 0, count: 0 },
    Mq { used: AtomicBool::new(false), buf: ptr::null_mut(), msg_size: 0, max_msgs: 0, head: 0, tail: 0, count: 0 },
    Mq { used: AtomicBool::new(false), buf: ptr::null_mut(), msg_size: 0, max_msgs: 0, head: 0, tail: 0, count: 0 },
    Mq { used: AtomicBool::new(false), buf: ptr::null_mut(), msg_size: 0, max_msgs: 0, head: 0, tail: 0, count: 0 },
    Mq { used: AtomicBool::new(false), buf: ptr::null_mut(), msg_size: 0, max_msgs: 0, head: 0, tail: 0, count: 0 },
    Mq { used: AtomicBool::new(false), buf: ptr::null_mut(), msg_size: 0, max_msgs: 0, head: 0, tail: 0, count: 0 },
    Mq { used: AtomicBool::new(false), buf: ptr::null_mut(), msg_size: 0, max_msgs: 0, head: 0, tail: 0, count: 0 },
    Mq { used: AtomicBool::new(false), buf: ptr::null_mut(), msg_size: 0, max_msgs: 0, head: 0, tail: 0, count: 0 },
]));

fn mqs() -> &'static mut [Mq; MAX_MQ] {
    unsafe { &mut *MQS.0.get() }
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_mq_create(
    _name: *const c_char,
    msg_size: u32,
    max_msgs: u32,
    _flag: u8,
) -> *mut c_void {
    let pool = mqs();
    for (i, q) in pool.iter_mut().enumerate() {
        if !q.used.swap(true, Ordering::AcqRel) {
            let total = (msg_size as usize) * (max_msgs as usize);
            let buf = unsafe { raw_alloc(total) };
            if buf.is_null() {
                q.used.store(false, Ordering::Release);
                return ptr::null_mut();
            }
            q.buf = buf;
            q.msg_size = msg_size as usize;
            q.max_msgs = max_msgs as usize;
            q.head = 0;
            q.tail = 0;
            q.count = 0;
            return &mut pool[i] as *mut Mq as *mut c_void;
        }
    }
    ptr::null_mut()
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_mq_delete(mq: *mut c_void) -> c_int {
    if mq.is_null() {
        return -1;
    }
    let q = unsafe { &mut *(mq as *mut Mq) };
    if !q.buf.is_null() {
        unsafe { raw_free(q.buf) };
        q.buf = ptr::null_mut();
    }
    q.used.store(false, Ordering::Release);
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_mq_send(mq: *mut c_void, buf: *const u8, size: u32) -> c_int {
    if mq.is_null() || buf.is_null() {
        return -1;
    }
    let q = unsafe { &mut *(mq as *mut Mq) };
    if q.count >= q.max_msgs {
        return -3; // full
    }
    let n = (size as usize).min(q.msg_size);
    unsafe {
        ptr::copy_nonoverlapping(buf, q.buf.add(q.tail * q.msg_size), n);
    }
    q.tail = (q.tail + 1) % q.max_msgs;
    q.count += 1;
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_mq_recv(mq: *mut c_void, buf: *mut u8, size: u32, timeout: i32) -> c_int {
    if mq.is_null() || buf.is_null() {
        return -1;
    }
    let q = unsafe { &mut *(mq as *mut Mq) };
    let start = now_ms();
    loop {
        if q.count > 0 {
            let n = (size as usize).min(q.msg_size);
            unsafe {
                ptr::copy_nonoverlapping(q.buf.add(q.head * q.msg_size), buf, n);
            }
            q.head = (q.head + 1) % q.max_msgs;
            q.count -= 1;
            return 0;
        }
        if timeout == 0 {
            return -2;
        }
        if timeout > 0 && now_ms().wrapping_sub(start) >= timeout as u32 {
            return -2;
        }
        pump();
        core::hint::spin_loop();
    }
}

// ---------------------------------------------------------------------------
// RT-Thread WLAN 设备框架 shim
// ---------------------------------------------------------------------------
#[repr(C)]
pub struct RtWlanDevOps {
    wlan_init: Option<extern "C" fn(*mut c_void) -> c_int>,
    wlan_mode: Option<extern "C" fn(*mut c_void, c_int) -> c_int>,
    wlan_scan: Option<extern "C" fn(*mut c_void, *mut c_void) -> c_int>,
    wlan_join: Option<extern "C" fn(*mut c_void, *mut c_void) -> c_int>,
    wlan_softap: Option<extern "C" fn(*mut c_void, *mut c_void) -> c_int>,
    wlan_disconnect: Option<extern "C" fn(*mut c_void) -> c_int>,
    wlan_ap_stop: Option<extern "C" fn(*mut c_void) -> c_int>,
    wlan_ap_deauth: Option<extern "C" fn(*mut c_void, *mut u8) -> c_int>,
    wlan_scan_stop: Option<extern "C" fn(*mut c_void) -> c_int>,
    wlan_get_rssi: Option<extern "C" fn(*mut c_void) -> c_int>,
    wlan_set_powersave: Option<extern "C" fn(*mut c_void, c_int) -> c_int>,
    wlan_get_powersave: Option<extern "C" fn(*mut c_void) -> c_int>,
    wlan_cfg_promisc: Option<extern "C" fn(*mut c_void, c_int) -> c_int>,
    wlan_cfg_filter: Option<extern "C" fn(*mut c_void, *mut c_void) -> c_int>,
    wlan_set_channel: Option<extern "C" fn(*mut c_void, c_int) -> c_int>,
    wlan_get_channel: Option<extern "C" fn(*mut c_void) -> c_int>,
    wlan_set_country: Option<extern "C" fn(*mut c_void, u32) -> c_int>,
    wlan_get_country: Option<extern "C" fn(*mut c_void) -> u32>,
    wlan_set_mac: Option<extern "C" fn(*mut c_void, *mut u8) -> c_int>,
    wlan_get_mac: Option<extern "C" fn(*mut c_void, *mut u8) -> c_int>,
    wlan_recv: Option<extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int>,
    wlan_send: Option<extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int>,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RtWlanInfo {
    security: i32,
    band: i32,
    datarate: u32,
    channel: i16,
    rssi: i16,
    ssid_len: u8,
    ssid_val: [u8; 33],
    bssid: [u8; 6],
    hidden: u8,
}

#[repr(C)]
struct RtWlanBuff {
    data: *const RtWlanInfo,
    len: i32,
}

#[derive(Clone, Copy)]
pub struct ScanEntry {
    pub ssid: [u8; 33],
    pub ssid_len: u8,
    pub bssid: [u8; 6],
    pub channel: u16,
    pub security: i32,
    pub rssi: i16,
}

impl ScanEntry {
    const EMPTY: Self = Self {
        ssid: [0; 33],
        ssid_len: 0,
        bssid: [0; 6],
        channel: 0,
        security: 0,
        rssi: -32768,
    };
}

const MAX_SCAN: usize = 24;
struct ScanStore {
    count: usize,
    entries: [ScanEntry; MAX_SCAN],
}
static SCAN_STORE: Global<ScanStore> = Global(UnsafeCell::new(ScanStore {
    count: 0,
    entries: [ScanEntry::EMPTY; MAX_SCAN],
}));
static SCAN_DONE: AtomicBool = AtomicBool::new(false);

fn scan_store() -> &'static mut ScanStore {
    unsafe { &mut *SCAN_STORE.0.get() }
}

static STA_DEV: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static STA_OPS: AtomicPtr<RtWlanDevOps> = AtomicPtr::new(ptr::null_mut());
static EVENT_LAST: AtomicU8 = AtomicU8::new(0xff);
static EVENT_COUNT: AtomicU32 = AtomicU32::new(0);

#[unsafe(no_mangle)]
pub extern "C" fn rt_wlan_dev_register(
    wlan: *mut c_void,
    name: *const c_char,
    ops: *const RtWlanDevOps,
    _flag: u32,
    _user_data: *mut c_void,
) -> c_int {
    unsafe {
        if cstr_eq(name, "wlan0") {
            STA_DEV.store(wlan, Ordering::Release);
            STA_OPS.store(ops as *mut RtWlanDevOps, Ordering::Release);
        }
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_wlan_dev_indicate_event_handle(
    _dev: *mut c_void,
    event: c_int,
    buff: *mut c_void,
) {
    EVENT_LAST.store(event as u8, Ordering::Relaxed);
    EVENT_COUNT.fetch_add(1, Ordering::Relaxed);
    if event == 9 && !buff.is_null() {
        let wb = unsafe { &*(buff as *const RtWlanBuff) };
        if !wb.data.is_null() && wb.len >= core::mem::size_of::<RtWlanInfo>() as i32 {
            let info = unsafe { *wb.data };
            let store = scan_store();
            if store.count < MAX_SCAN && info.ssid_len <= 32 {
                let mut e = ScanEntry::EMPTY;
                let n = info.ssid_len as usize;
                e.ssid[..n].copy_from_slice(&info.ssid_val[..n]);
                e.ssid_len = info.ssid_len;
                e.bssid = info.bssid;
                e.channel = if info.channel > 0 {
                    info.channel as u16
                } else {
                    0
                };
                e.security = info.security;
                e.rssi = info.rssi;
                store.entries[store.count] = e;
                store.count += 1;
            }
        }
    } else if event == 10 {
        SCAN_DONE.store(true, Ordering::Release);
        defmt::info!("[WLAN] scan done, {} results", scan_store().count as u32);
    } else {
        defmt::info!("[WLAN] event={}", event);
    }
}

static RX_COPY: Global<[u8; 1536]> = Global(UnsafeCell::new([0u8; 1536]));

#[unsafe(no_mangle)]
pub extern "C" fn rt_wlan_dev_report_data(
    _dev: *mut c_void,
    buff: *mut c_void,
    _len: c_int,
) -> c_int {
    // buff 是 lwIP pbuf 指针; 返回 0 表示由本层接管并释放
    if !buff.is_null() {
        let p = buff as *mut Pbuf;
        let total = unsafe { (*p).tot_len as usize };
        let copy = unsafe { &mut *RX_COPY.0.get() };
        let mut off = 0usize;
        let mut cur = p;
        while !cur.is_null() && off < total && off < copy.len() {
            unsafe {
                let len = (*cur).len as usize;
                if len > 0 {
                    let n = len.min(total - off).min(copy.len() - off);
                    ptr::copy_nonoverlapping((*cur).payload, copy.as_mut_ptr().add(off), n);
                    off += n;
                }
                cur = (*cur).next;
            }
        }
        if off > 0 {
            crate::net::rx_push(&copy[..off]);
        }
        pbuf_free(p);
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn rt_wlan_dev_promisc_handler(_dev: *mut c_void, _data: *mut c_void, _len: c_int) {}

// ---------------------------------------------------------------------------
// 固件镜像读取 (W25Q128 0x180000 处存放 RBL 的原始固件负载)
// ---------------------------------------------------------------------------
#[unsafe(no_mangle)]
pub extern "C" fn wiced_platform_resource_size(resource: c_int) -> c_int {
    if resource == 0 {
        WIFI_IMG_SIZE as c_int
    } else {
        0
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn wiced_platform_resource_read(
    resource: c_int,
    offset: u32,
    buffer: *mut u8,
    buffer_size: u32,
) -> c_int {
    if resource != 0 || buffer.is_null() || offset >= WIFI_IMG_SIZE {
        return 0;
    }
    let avail = (WIFI_IMG_SIZE - offset).min(buffer_size) as usize;
    let dst = unsafe { core::slice::from_raw_parts_mut(buffer, avail) };
    let mut done = 0usize;
    while done < avail {
        let n = (avail - done).min(512);
        w25q128::read_raw(
            WIFI_IMG_FLASH_ADDR + offset + done as u32,
            &mut dst[done..done + n],
        );
        done += n;
    }
    avail as c_int
}

// ---------------------------------------------------------------------------
// 日志回调 (供 C shim 调用)
// ---------------------------------------------------------------------------
#[unsafe(no_mangle)]
pub extern "C" fn wiced_log_str(s: *const c_char) {
    if s.is_null() {
        return;
    }
    let bytes = unsafe { core::slice::from_raw_parts(s as *const u8, cstr_len(s)) };
    if let Ok(txt) = core::str::from_utf8(bytes) {
        defmt::info!("[WICED] {}", txt);
    } else {
        defmt::info!("[WICED] <non-utf8 {} bytes>", bytes.len() as u32);
    }
}

// ---------------------------------------------------------------------------
// 对外 Rust API
// ---------------------------------------------------------------------------
pub fn wifi_init() -> c_int {
    let r = unsafe { wifi_hw_init() };
    if r != 0 {
        return r;
    }
    let dev = STA_DEV.load(Ordering::Acquire);
    let ops = STA_OPS.load(Ordering::Acquire);
    if dev.is_null() || ops.is_null() {
        return -1;
    }
    let ops_ref = unsafe { &*ops };
    let Some(init_fn) = ops_ref.wlan_init else {
        return -1;
    };
    let r = init_fn(dev);
    if r == 0 {
        if let Some(mode_fn) = ops_ref.wlan_mode {
            let _ = mode_fn(dev, 1);
        }
    }
    r
}

#[repr(C)]
struct RtWlanSsid {
    len: u8,
    val: [u8; 33],
}

#[repr(C)]
struct RtWlanKey {
    len: u8,
    val: [u8; 33],
}

#[repr(C)]
struct RtStaInfo {
    ssid: RtWlanSsid,
    key: RtWlanKey,
    bssid: [u8; 6],
    channel: u16,
    security: i32,
}

pub const SECURITY_WPA2_AES_PSK: i32 = 0x0040_0004;
pub const SECURITY_WPA2_MIXED_PSK: i32 = 0x0040_0006;

pub fn sta_join(ssid: &str, password: &str, security: i32) -> c_int {
    let dev = STA_DEV.load(Ordering::Acquire);
    let ops = STA_OPS.load(Ordering::Acquire);
    if dev.is_null() || ops.is_null() {
        return -1;
    }
    let ops_ref = unsafe { &*ops };
    let Some(join_fn) = ops_ref.wlan_join else {
        return -1;
    };
    let mut info = RtStaInfo {
        ssid: RtWlanSsid {
            len: 0,
            val: [0; 33],
        },
        key: RtWlanKey {
            len: 0,
            val: [0; 33],
        },
        bssid: [0; 6],
        channel: 0,
        security,
    };
    let sl = ssid.as_bytes().len().min(32);
    info.ssid.len = sl as u8;
    info.ssid.val[..sl].copy_from_slice(&ssid.as_bytes()[..sl]);
    let pl = password.as_bytes().len().min(32);
    info.key.len = pl as u8;
    info.key.val[..pl].copy_from_slice(&password.as_bytes()[..pl]);
    join_fn(dev, &mut info as *mut RtStaInfo as *mut c_void)
}

pub fn scan_start() -> c_int {
    let dev = STA_DEV.load(Ordering::Acquire);
    let ops = STA_OPS.load(Ordering::Acquire);
    if dev.is_null() || ops.is_null() {
        return -1;
    }
    let ops_ref = unsafe { &*ops };
    let Some(scan_fn) = ops_ref.wlan_scan else {
        return -1;
    };
    let st = scan_store();
    st.count = 0;
    SCAN_DONE.store(false, Ordering::Release);
    scan_fn(dev, ptr::null_mut())
}

pub fn scan_wait(timeout_ms: u32) -> bool {
    let start = now_ms();
    while !SCAN_DONE.load(Ordering::Acquire) {
        pump();
        if now_ms().wrapping_sub(start) >= timeout_ms {
            return false;
        }
        core::hint::spin_loop();
    }
    true
}

pub fn scan_count() -> usize {
    scan_store().count
}

pub fn scan_find(ssid: &str) -> Option<ScanEntry> {
    let st = scan_store();
    let tb = ssid.as_bytes();
    let mut best: Option<ScanEntry> = None;
    for i in 0..st.count {
        let e = st.entries[i];
        if e.ssid_len as usize == tb.len() && &e.ssid[..tb.len()] == tb {
            if best.map_or(true, |b| e.rssi > b.rssi) {
                best = Some(e);
            }
        }
    }
    best
}

pub fn sta_join_at(
    ssid: &str,
    password: &str,
    security: i32,
    bssid: [u8; 6],
    channel: u16,
) -> c_int {
    let dev = STA_DEV.load(Ordering::Acquire);
    let ops = STA_OPS.load(Ordering::Acquire);
    if dev.is_null() || ops.is_null() {
        return -1;
    }
    let ops_ref = unsafe { &*ops };
    let Some(join_fn) = ops_ref.wlan_join else {
        return -1;
    };
    let mut info = RtStaInfo {
        ssid: RtWlanSsid {
            len: 0,
            val: [0; 33],
        },
        key: RtWlanKey {
            len: 0,
            val: [0; 33],
        },
        bssid,
        channel,
        security,
    };
    let sl = ssid.as_bytes().len().min(32);
    info.ssid.len = sl as u8;
    info.ssid.val[..sl].copy_from_slice(&ssid.as_bytes()[..sl]);
    let pl = password.as_bytes().len().min(32);
    info.key.len = pl as u8;
    info.key.val[..pl].copy_from_slice(&password.as_bytes()[..pl]);
    join_fn(dev, &mut info as *mut RtStaInfo as *mut c_void)
}

pub fn sta_get_mac() -> Option<[u8; 6]> {
    let dev = STA_DEV.load(Ordering::Acquire);
    let ops = STA_OPS.load(Ordering::Acquire);
    if dev.is_null() || ops.is_null() {
        return None;
    }
    let ops_ref = unsafe { &*ops };
    let get_mac = ops_ref.wlan_get_mac?;
    let mut mac = [0u8; 6];
    if get_mac(dev, mac.as_mut_ptr()) == 0 {
        Some(mac)
    } else {
        None
    }
}

/// 发送一帧以太网数据 (由 WICED 添加 SDPCM 头并经 SDIO 发出)
pub fn send_ethernet_frame(frame: &[u8]) -> bool {
    let dev = STA_DEV.load(Ordering::Acquire);
    let ops = STA_OPS.load(Ordering::Acquire);
    if dev.is_null() || ops.is_null() {
        return false;
    }
    let ops_ref = unsafe { &*ops };
    let Some(send_fn) = ops_ref.wlan_send else {
        return false;
    };
    if frame.len() > 1600 {
        return false;
    }
    let p = pbuf_alloc(4, frame.len() as u16, 0);
    if p.is_null() {
        return false;
    }
    unsafe {
        ptr::copy_nonoverlapping(frame.as_ptr(), (*p).payload, frame.len());
    }
    let r = send_fn(dev, p as *mut c_void, frame.len() as c_int);
    pbuf_free(p);
    r == 0
}

pub fn last_event() -> (u8, u32) {
    (
        EVENT_LAST.load(Ordering::Relaxed),
        EVENT_COUNT.load(Ordering::Relaxed),
    )
}
