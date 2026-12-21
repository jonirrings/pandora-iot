#![allow(dead_code)]

//! USB OTG FS 复合设备 (MSC TF 卡 + CDC ACM 命令行) 的初始化与任务。

use embassy_executor::InterruptExecutor;
use embassy_stm32::Peri;
use embassy_stm32::interrupt::Priority;
use embassy_stm32::interrupt::typelevel::{Handler, Interrupt, TIM7};
use embassy_stm32::peripherals::{PA11, PA12, USB_OTG_FS};
use embassy_usb::class::cdc_acm;
use static_cell::StaticCell;

use crate::state::SdMutex;
use crate::usb_cdc;
use crate::usb_msc;

// USB OTG FS (PA11=DM, PA12=DP) 中断
embassy_stm32::bind_interrupts!(pub struct UsbIrqs {
    OTG_FS => embassy_stm32::usb::InterruptHandler<embassy_stm32::peripherals::USB_OTG_FS>;
});

// USB 协议栈与 MSC 任务放到高优先级中断执行器 (借用未使用的 TIM7 向量作软件中断),
// 避免主循环的 LCD/传感器/UART 阻塞操作拖慢 USB Bulk 传输。
static USB_EXECUTOR: InterruptExecutor = InterruptExecutor::new();
struct UsbExecHandler;
impl Handler<TIM7> for UsbExecHandler {
    unsafe fn on_interrupt() {
        unsafe { USB_EXECUTOR.on_interrupt() };
    }
}
embassy_stm32::bind_interrupts!(struct UsbExecIrqs {
    TIM7 => UsbExecHandler;
});

type UsbDriver = embassy_stm32::usb::Driver<'static, USB_OTG_FS>;
type UsbDevice = embassy_usb::UsbDevice<'static, UsbDriver>;
type UsbEpIn = embassy_usb_synopsys_otg::Endpoint<'static, embassy_usb_synopsys_otg::In>;
type UsbEpOut = embassy_usb_synopsys_otg::Endpoint<'static, embassy_usb_synopsys_otg::Out>;
type UsbCdcSender = cdc_acm::Sender<'static, UsbDriver>;
type UsbCdcReceiver = cdc_acm::Receiver<'static, UsbDriver>;

/// CDC sender/receiver 内部含 RefCell (单线程安全)，仅运行在 USB_EXECUTOR 单任务上下文。
struct SendCdcSender(UsbCdcSender);
unsafe impl Send for SendCdcSender {}
struct SendCdcReceiver(UsbCdcReceiver);
unsafe impl Send for SendCdcReceiver {}

/// UsbDevice 内部持有 `&mut dyn Handler`，embassy-usb 没有给该 trait object 加 Send 约束。
/// 实际上 Control handler 只是空标记，且整个 USB 协议栈只在 USB_EXECUTOR 单个中断执行器上运行，
/// 因此把 UsbDevice 所有权移动到该执行器是安全的（单核、无并发访问）。
struct SendUsbDevice(UsbDevice);
unsafe impl Send for SendUsbDevice {}

static USB_EP_OUT_BUF: StaticCell<[u8; 256]> = StaticCell::new();
static USB_CFG_DESC_BUF: StaticCell<[u8; 256]> = StaticCell::new();
static USB_BOS_DESC_BUF: StaticCell<[u8; 64]> = StaticCell::new();
static USB_MSOS_DESC_BUF: StaticCell<[u8; 32]> = StaticCell::new();
static USB_CONTROL_BUF: StaticCell<[u8; 64]> = StaticCell::new();
static USB_MSC_CTRL: StaticCell<usb_msc::Control> = StaticCell::new();
static USB_CDC_STATE: StaticCell<cdc_acm::State<'static>> = StaticCell::new();

pub(crate) fn start(
    usb_peri: Peri<'static, USB_OTG_FS>,
    dp: Peri<'static, PA12>,
    dm: Peri<'static, PA11>,
    sd_mutex: &'static SdMutex,
) {
    let ep_out_buf = USB_EP_OUT_BUF.init([0u8; 256]);
    let usb_driver = embassy_stm32::usb::Driver::new_fs(
        usb_peri,
        UsbIrqs,
        dp,
        dm,
        ep_out_buf,
        embassy_stm32::usb::Config::default(),
    );
    let mut usb_cfg = embassy_usb::Config::new(0x0483, 0x5720);
    usb_cfg.manufacturer = Some("Pandora");
    usb_cfg.product = Some("Pandora TF MSC + CDC");
    usb_cfg.serial_number = Some("PANDORA-TF");
    usb_cfg.composite_with_iads = true;
    usb_cfg.device_class = 0xEF;
    usb_cfg.device_sub_class = 0x02;
    usb_cfg.device_protocol = 0x01;
    usb_cfg.self_powered = true;
    usb_cfg.max_power = 100;
    let cfg_desc = USB_CFG_DESC_BUF.init([0u8; 256]);
    let bos_desc = USB_BOS_DESC_BUF.init([0u8; 64]);
    let msos_desc = USB_MSOS_DESC_BUF.init([0u8; 32]);
    let control_buf = USB_CONTROL_BUF.init([0u8; 64]);
    let mut builder = embassy_usb::Builder::new(
        usb_driver,
        usb_cfg,
        cfg_desc,
        bos_desc,
        msos_desc,
        control_buf,
    );
    let ctrl = USB_MSC_CTRL.init(usb_msc::Control);
    let (usb_ep_out, usb_ep_in) = usb_msc::new_class(&mut builder, ctrl);
    let cdc_state = USB_CDC_STATE.init(cdc_acm::State::new());
    let cdc = cdc_acm::CdcAcmClass::new(&mut builder, cdc_state, 64);
    let (cdc_tx, cdc_rx) = cdc.split();
    let usb_dev = builder.build();
    defmt::info!("USB composite ready: MSC (TF card) + CDC ACM command console");
    // USB 中断保持默认最高优先级, 软件执行器用较低优先级 P2
    TIM7::set_priority(Priority::P2);
    let usb_sp = USB_EXECUTOR.start(embassy_stm32::pac::Interrupt::TIM7);
    usb_sp.spawn(usb_device_task(SendUsbDevice(usb_dev)).unwrap());
    usb_sp.spawn(usb_msc_task(usb_ep_out, usb_ep_in, sd_mutex).unwrap());
    usb_sp.spawn(usb_cdc_rx_task(SendCdcReceiver(cdc_rx)).unwrap());
    usb_sp.spawn(usb_cdc_tx_task(SendCdcSender(cdc_tx)).unwrap());
}

#[embassy_executor::task]
async fn usb_device_task(mut dev: SendUsbDevice) {
    dev.0.run().await;
}

#[embassy_executor::task]
async fn usb_msc_task(ep_out: UsbEpOut, ep_in: UsbEpIn, sd: &'static SdMutex) {
    let mut ep_out = ep_out;
    let mut ep_in = ep_in;
    usb_msc::run(&mut ep_out, &mut ep_in, sd).await;
}

#[embassy_executor::task]
async fn usb_cdc_rx_task(wrap: SendCdcReceiver) {
    let mut rx = wrap.0;
    let mut buf = [0u8; 64];
    loop {
        rx.wait_connection().await;
        loop {
            match rx.read_packet(&mut buf).await {
                Ok(n) => {
                    if n > 0 {
                        usb_cdc::push_rx(&buf[..n]);
                    }
                }
                Err(_) => break,
            }
        }
        embassy_time::Timer::after(embassy_time::Duration::from_millis(20)).await;
    }
}

#[embassy_executor::task]
async fn usb_cdc_tx_task(wrap: SendCdcSender) {
    let mut tx = wrap.0;
    loop {
        let msg = usb_cdc::recv_tx().await;
        tx.wait_connection().await;
        let len = msg.len as usize;
        let mut off = 0usize;
        while off < len {
            let end = (off + 64).min(len);
            if tx.write_packet(&msg.data[off..end]).await.is_err() {
                break;
            }
            off = end;
        }
    }
}
