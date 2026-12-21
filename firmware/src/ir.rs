#![allow(dead_code)]

//! NEC 红外遥控接收 (TIM3_CH4 / PB1 输入捕获)
//! 解码方式与官方实验21 reception.c 一致: 捕获高电平脉宽, 4.5ms 同步头 + 32 位
//! 地址/地址反码/控制码/控制反码, 2.5ms 重复码计数。
//! 注意: 按官方移位方式得到的 key 值为 NEC 控制码的位反转 (例如 POWER=162/0xA2,
//! 对应标准 NEC 命令 0x45), 与官方 Remote_Scan 键值表一致。

use core::cell::RefCell;

use embassy_stm32::interrupt::typelevel::{Handler, Interrupt, TIM3};
use embassy_stm32::pac::gpio::vals::Idr;
use embassy_stm32::timer::low_level::{
    CountingMode, FilterValue, InputCaptureMode, InputTISelection, Timer,
};
use embassy_stm32::timer::Channel;
use embassy_stm32::time::Hertz;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::blocking_mutex::Mutex;

#[derive(Clone, Copy)]
pub struct IrEvent {
    /// 官方移位键值 (例如 162=POWER)
    pub key: u8,
    /// 标准 NEC 命令字节
    pub nec_cmd: u8,
    /// 标准 NEC 地址字节
    pub addr: u8,
    /// 连发码次数 (按住不放时递增)
    pub repeat: u8,
    pub symbol: &'static str,
}

struct IrState {
    sta: u8,
    rec: u32,
    cnt: u8,
    last_key: u8,
    last_cnt: u8,
    last_cmd: u8,
    last_addr: u8,
    last_repeat: u8,
    last_symbol: &'static str,
    last_seq: u32,
    frame_seq: u32,
    seen: bool,
    total: u32,
}

static IR_STATE: Mutex<CriticalSectionRawMutex, RefCell<IrState>> =
    Mutex::new(RefCell::new(IrState {
        sta: 0,
        rec: 0,
        cnt: 0,
        last_key: 0,
        last_cnt: 0,
        last_cmd: 0,
        last_addr: 0,
        last_repeat: 0,
        last_symbol: "--",
        last_seq: 0,
        frame_seq: 0,
        seen: false,
        total: 0,
    }));

fn rev8(v: u8) -> u8 {
    let mut x = v;
    x = ((x & 0xF0) >> 4) | ((x & 0x0F) << 4);
    x = ((x & 0xCC) >> 2) | ((x & 0x33) << 2);
    x = ((x & 0xAA) >> 1) | ((x & 0x55) << 1);
    x
}

pub fn symbol_for(key: u8) -> &'static str {
    match key {
        162 => "POWER",
        98 => "UP",
        2 => "PLAY",
        226 => "ALIENTEK",
        194 => "RIGHT",
        34 => "LEFT",
        224 => "VOL-",
        168 => "DOWN",
        144 => "VOL+",
        104 => "1",
        152 => "2",
        176 => "3",
        48 => "4",
        24 => "5",
        122 => "6",
        16 => "7",
        56 => "8",
        90 => "9",
        66 => "0",
        82 => "DELETE",
        _ => "UNKNOWN",
    }
}

/// 配置 TIM3_CH4 输入捕获 (PB1 由调用方设为 AF2 上拉输入)
pub fn init(tim: Timer<'static, embassy_stm32::peripherals::TIM3>) {
    let mut tim = tim;
    tim.set_counting_mode(CountingMode::EdgeAlignedUp);
    tim.set_tick_freq(Hertz(1_000_000)); // 1us 计数
    tim.set_max_compare_value(10000u16); // 10ms 溢出
    tim.set_autoreload_preload(true);
    tim.set_input_ti_selection(Channel::Ch4, InputTISelection::Normal);
    tim.set_input_capture_mode(Channel::Ch4, InputCaptureMode::Rising);
    tim.set_input_capture_prescaler(Channel::Ch4, 0);
    tim.set_input_capture_filter(Channel::Ch4, FilterValue::FCK_INT_N8);
    tim.enable_channel(Channel::Ch4, true);
    tim.enable_input_interrupt(Channel::Ch4, true);
    tim.enable_update_interrupt(true);
    let _ = tim.clear_update_interrupt();
    tim.clear_input_interrupt(Channel::Ch4);
    tim.generate_update_event();
    tim.start();
    // NVIC 使能 TIM3 中断
    TIM3::unpend();
    unsafe { TIM3::enable() };
    // 保持 TIM3 时钟使能: 泄漏 Timer 句柄 (等价常驻)
    core::mem::forget(tim);
}

/// 进入 Stop2 待机前: 复位解码状态, 清 TIM3 标志, 关闭 10ms 更新中断,
/// 保留 CH4 上升沿捕获使能 (PB1 由 EXTI1 下降沿唤醒, 随后 TIM3 捕获同步头结束的上升沿)
pub fn prepare_standby() {
    IR_STATE.lock(|cell| {
        let mut st = cell.borrow_mut();
        st.sta = 0;
        st.rec = 0;
        st.cnt = 0;
    });
    let regs = embassy_stm32::pac::TIM3;
    regs.ccer().modify(|w| {
        w.set_ccnp(3, false);
        w.set_ccp(3, false);
    });
    regs.cnt().write(|w| w.set_cnt(0));
    regs.sr().modify(|w| {
        w.set_uif(false);
        w.set_ccif(3, false);
    });
    regs.dier().modify(|w| {
        w.set_uie(false);
        w.set_ccie(3, true);
    });
    <TIM3 as Interrupt>::unpend();
}

/// Stop2 唤醒后恢复 TIM3 输入捕获中断
pub fn arm_after_wake() {
    let regs = embassy_stm32::pac::TIM3;
    regs.sr().modify(|w| {
        w.set_uif(false);
        w.set_ccif(3, false);
    });
    regs.dier().modify(|w| {
        w.set_uie(true);
        w.set_ccie(3, true);
    });
    <TIM3 as Interrupt>::unpend();
}

/// TIM3 中断入口: 处理更新事件(10ms 超时)与 CH4 输入捕获
pub unsafe fn on_tim3_irq() {
    let regs = embassy_stm32::pac::TIM3;
    let sr = regs.sr().read();
    let upd = sr.uif();
    let cap = sr.ccif(3);
    if !upd && !cap {
        return;
    }
    if upd {
        regs.sr().modify(|w| w.set_uif(false));
    }
    if cap {
        regs.sr().modify(|w| w.set_ccif(3, false));
    }

    IR_STATE.lock(|cell| {
        let mut st = cell.borrow_mut();
        if upd {
            if st.sta & 0x80 != 0 {
                st.sta &= !0x10;
                if (st.sta & 0x0F) == 0 {
                    st.sta |= 1 << 6;
                }
                if (st.sta & 0x0F) < 14 {
                    st.sta += 1;
                } else {
                    st.sta &= !(1 << 7);
                    st.sta &= 0xF0;
                }
            }
        }
        if cap {
            let rdata_high = embassy_stm32::pac::GPIOB.idr().read().idr(1) == Idr::HIGH;
            if rdata_high {
                // 上升沿: 切换为下降沿捕获, 清零计数器
                regs.ccer().modify(|w| {
                    w.set_ccnp(3, false);
                    w.set_ccp(3, true);
                });
                regs.cnt().write(|w| w.set_cnt(0));
                st.sta |= 0x10;
            } else {
                // 下降沿: 读取高电平脉宽 Dval
                let dval = regs.ccr(3).read().ccr() as u16;
                regs.ccer().modify(|w| {
                    w.set_ccnp(3, false);
                    w.set_ccp(3, false);
                });
                if st.sta & 0x10 != 0 {
                    if st.sta & 0x80 != 0 {
                        if dval > 200 && dval < 900 {
                            st.rec <<= 1;
                        } else if dval > 1200 && dval < 2000 {
                            st.rec = (st.rec << 1) | 1;
                        } else if dval > 2000 && dval < 3000 {
                            st.cnt = st.cnt.wrapping_add(1);
                            st.sta &= 0xF0;
                        }
                    } else if dval > 4000 && dval < 5000 {
                        st.sta |= 1 << 7;
                        st.cnt = 0;
                        st.frame_seq = st.frame_seq.wrapping_add(1);
                    }
                }
                st.sta &= !(1 << 4);
            }
        }
    });
}

/// 主循环轮询: 有新按键帧或连发次数变化时返回事件
pub fn scan() -> Option<IrEvent> {
    IR_STATE.lock(|cell| {
        let mut st = cell.borrow_mut();
        if st.sta & (1 << 6) == 0 {
            return None;
        }
        let rec = st.rec;
        let t1 = (rec >> 24) as u8;
        let t2 = ((rec >> 16) & 0xFF) as u8;
        let c1 = ((rec >> 8) & 0xFF) as u8;
        let c2 = (rec & 0xFF) as u8;
        let valid = t1 == !t2 && c1 == !c2 && (st.sta & 0x80) != 0;
        if !valid {
            // 无效/干扰帧只丢弃当前解码状态，保留最近一次有效按键信息
            st.sta &= !(1 << 6);
            st.cnt = 0;
            return None;
        }
        let key = c1;
        let cnt = st.cnt;
        let new_frame = st.frame_seq != st.last_seq;
        if new_frame || cnt != st.last_cnt || !st.seen {
            if new_frame || !st.seen {
                st.total = st.total.wrapping_add(1);
            }
            st.last_seq = st.frame_seq;
            st.last_key = key;
            st.last_cnt = cnt;
            st.last_cmd = rev8(key);
            st.last_addr = rev8(t1);
            st.last_repeat = cnt;
            st.last_symbol = symbol_for(key);
            st.seen = true;
            Some(IrEvent {
                key,
                nec_cmd: st.last_cmd,
                addr: st.last_addr,
                repeat: cnt,
                symbol: st.last_symbol,
            })
        } else {
            None
        }
    })
}

/// 清空红外接收状态/统计 (供页面 KEY1 清除)
pub fn reset_stats() {
    IR_STATE.lock(|cell| {
        let mut st = cell.borrow_mut();
        st.sta = 0;
        st.rec = 0;
        st.cnt = 0;
        st.last_key = 0;
        st.last_cnt = 0;
        st.last_cmd = 0;
        st.last_addr = 0;
        st.last_repeat = 0;
        st.last_symbol = "--";
        st.last_seq = 0;
        st.frame_seq = 0;
        st.seen = false;
        st.total = 0;
    });
}

pub struct IrStatus {
    pub seen: bool,
    pub key: u8,
    pub nec_cmd: u8,
    pub addr: u8,
    pub repeat: u8,
    pub symbol: &'static str,
    pub total: u32,
}

pub fn status() -> IrStatus {
    IR_STATE.lock(|cell| {
        let st = cell.borrow();
        IrStatus {
            seen: st.seen,
            key: st.last_key,
            nec_cmd: st.last_cmd,
            addr: st.last_addr,
            repeat: st.last_repeat,
            symbol: st.last_symbol,
            total: st.total,
        }
    })
}

struct IrHandler;
impl Handler<TIM3> for IrHandler {
    unsafe fn on_interrupt() {
        unsafe { on_tim3_irq() };
    }
}

embassy_stm32::bind_interrupts!(pub struct IrIrqs {
    TIM3 => IrHandler;
});

