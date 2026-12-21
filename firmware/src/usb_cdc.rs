#![allow(dead_code)]

//! USB CDC ACM 命令行的数据通道: USB RX 任务把收到的字节推入 SPSC 环形缓冲，
//! 主循环轮询解析；命令行回复通过 TX channel 交给 USB TX 任务发送。

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicUsize, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;

const RX_SIZE: usize = 256;
const RX_MASK: usize = RX_SIZE - 1;

struct RxBuf(UnsafeCell<[u8; RX_SIZE]>);
unsafe impl Sync for RxBuf {}
static RX_DATA: RxBuf = RxBuf(UnsafeCell::new([0u8; RX_SIZE]));
static RX_HEAD: AtomicUsize = AtomicUsize::new(0);
static RX_TAIL: AtomicUsize = AtomicUsize::new(0);

pub const TX_MSG_MAX: usize = 120;
#[derive(Clone, Copy)]
pub struct TxMsg {
    pub len: u8,
    pub data: [u8; TX_MSG_MAX],
}

static TX_CH: Channel<CriticalSectionRawMutex, TxMsg, 32> = Channel::new();

pub fn push_rx(data: &[u8]) {
    for &b in data {
        let head = RX_HEAD.load(Ordering::Relaxed);
        let next = (head + 1) & RX_MASK;
        if next != RX_TAIL.load(Ordering::Acquire) {
            unsafe {
                (*RX_DATA.0.get())[head] = b;
            }
            RX_HEAD.store(next, Ordering::Release);
        }
    }
}

pub fn poll_byte() -> Option<u8> {
    let tail = RX_TAIL.load(Ordering::Relaxed);
    if tail == RX_HEAD.load(Ordering::Acquire) {
        return None;
    }
    let b = unsafe { (*RX_DATA.0.get())[tail] };
    RX_TAIL.store((tail + 1) & RX_MASK, Ordering::Release);
    Some(b)
}

/// 发送原始字节到 USB CDC (用于命令行回显等短数据，不追加 CRLF)
pub fn send_bytes(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    let mut msg = TxMsg {
        len: 0,
        data: [0u8; TX_MSG_MAX],
    };
    let n = bytes.len().min(TX_MSG_MAX);
    msg.data[..n].copy_from_slice(&bytes[..n]);
    msg.len = n as u8;
    let _ = TX_CH.try_send(msg);
}

pub fn send_line(s: &str) {
    let mut msg = TxMsg {
        len: 0,
        data: [0u8; TX_MSG_MAX],
    };
    let bytes = s.as_bytes();
    let n = bytes.len().min(TX_MSG_MAX - 2);
    msg.data[..n].copy_from_slice(&bytes[..n]);
    msg.data[n] = b'\r';
    msg.data[n + 1] = b'\n';
    msg.len = (n + 2) as u8;
    let _ = TX_CH.try_send(msg);
}

pub async fn recv_tx() -> TxMsg {
    TX_CH.receive().await
}
