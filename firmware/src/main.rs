#![no_std]
#![no_main]

extern crate alloc;

use core::sync::atomic::Ordering;

use embassy_executor::Spawner;
use embassy_stm32::adc::{Adc, SampleTime};
use embassy_stm32::dac::{Ch1, DacChannel, Value};
use embassy_stm32::exti::ExtiInput;
use embassy_stm32::flash::{Blocking as FlashBlocking, Flash};
use embassy_stm32::gpio::{Level, Output, Pull, Speed};
use embassy_stm32::interrupt::typelevel::{Handler, Interrupt, TIM4, USART1};
use embassy_stm32::mode::Async;
use embassy_stm32::rcc::{
    Config as RccConfig, Hse, HseMode, LsConfig, Pll, PllMul, PllPDiv, PllPreDiv, PllQDiv, PllRDiv,
    PllSource, Sysclk,
};
use embassy_stm32::rng::Rng;
use embassy_stm32::rtc::{DateTime, DayOfWeek, Rtc};
use embassy_stm32::sdmmc::{Config as SdmmcConfig, Sdmmc};
use embassy_stm32::spi::{Config as SpiConfig, Spi};
use embassy_stm32::time::Hertz;
use embassy_stm32::usart::{Config as UartConfig, Uart};
use embassy_stm32::wdg::{IndependentWatchdog, WindowWatchdog};
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Instant, Timer};

mod aht10;
mod ap3216c;
mod audio;
mod config;
mod console;
mod dma_test;
mod dsp;
mod eeprom;
mod es8388;
mod fat32;
mod font;
mod font_zh;
mod i2c_bitbang;
mod icm20608;
mod ir;
mod ir_tx;
mod jpeg;
mod lcd;
mod net;
mod picture;
mod power;
mod pwm;
mod ram2;
mod sd_card;
mod shell;
mod state;
mod storage;
mod ui;
mod usb_app;
mod usb_cdc;
mod usb_msc;
mod w25q128;
mod wiced;

use static_cell::StaticCell;

use aht10::Aht10;
use ap3216c::Ap3216c;
use config::NodeConfig;
use i2c_bitbang::BitI2c;
use icm20608::Icm20608;
use lcd::{COLOR_BLACK, COLOR_GREEN, COLOR_RED, COLOR_YELLOW, LCD_HEIGHT, LCD_WIDTH, Lcd};
use power::standby_loop;
use sd_card::SdCard;
use state::*;
use storage::handle_sd_mounted;
use ui::*;
use w25q128::W25q128;

pub(crate) use power::wwdg_pet;

// AP6181 的 SDMMC1 驱动需要 'static 生命周期以便 WICED 同步回调中使用
static SDMMC_CELL: StaticCell<Sdmmc<'static>> = StaticCell::new();

// AP6181 SDIO: SDMMC1 + DMA2_CH4
embassy_stm32::bind_interrupts!(struct ApSdIrqs {
    SDMMC1 => embassy_stm32::sdmmc::InterruptHandler<embassy_stm32::peripherals::SDMMC1>;
    DMA2_CHANNEL4 => embassy_stm32::dma::InterruptHandler<embassy_stm32::peripherals::DMA2_CH4>;
});

static SD_CARD_CELL: StaticCell<SdMutex> = StaticCell::new();

// 按键 EXTI: KEY0=PD10(EXTI10), KEY1=PD9(EXTI9), KEY2=PD8(EXTI8)
embassy_stm32::bind_interrupts!(struct KeyIrqs {
    EXTI9_5 => embassy_stm32::exti::InterruptHandler<embassy_stm32::interrupt::typelevel::EXTI9_5>;
    EXTI15_10 => embassy_stm32::exti::InterruptHandler<embassy_stm32::interrupt::typelevel::EXTI15_10>;
});

// 硬件随机数 RNG
embassy_stm32::bind_interrupts!(struct RngIrqs {
    RNG => embassy_stm32::rng::InterruptHandler<embassy_stm32::peripherals::RNG>;
});

struct ConsoleUartHandler;
impl Handler<USART1> for ConsoleUartHandler {
    unsafe fn on_interrupt() {
        unsafe { console::on_irq() };
    }
}
embassy_stm32::bind_interrupts!(struct ConsoleIrqs {
    USART1 => ConsoleUartHandler;
});

// 链接 defmt 的 RTT 传输通道与 panic handler
use defmt_rtt as _;
use panic_probe as _;

#[defmt::panic_handler]
fn defmt_panic() -> ! {
    panic_probe::hard_fault()
}

#[embassy_executor::main]
async fn main(sp: Spawner) {
    {
        let csr = embassy_stm32::pac::RCC.csr().read();
        let flags = (csr.pinrstf() as u32)
            | ((csr.borrstf() as u32) << 1)
            | ((csr.sftrstf() as u32) << 2)
            | ((csr.iwdgrstf() as u32) << 3)
            | ((csr.wwdgrstf() as u32) << 4)
            | ((csr.lpwrrstf() as u32) << 5);
        BOOT_RESET_FLAGS.store(flags, Ordering::Relaxed);
        defmt::info!(
            "RESET flags: pin={} bor={} sft={} iwdg={} wwdg={} lpwrrst={}",
            csr.pinrstf(),
            csr.borrstf(),
            csr.sftrstf(),
            csr.iwdgrstf(),
            csr.wwdgrstf(),
            csr.lpwrrstf()
        );
        embassy_stm32::pac::RCC.csr().modify(|w| w.set_rmvf(true));
    }
    defmt::info!("Pandora IoT firmware booting");

    // 时钟: 板载 8MHz 晶振 -> PLL(8MHz/1*20/2) -> 80MHz SYSCLK
    let mut config = embassy_stm32::Config::default();
    config.rcc = RccConfig {
        hse: Some(Hse {
            freq: Hertz(8_000_000),
            mode: HseMode::Oscillator,
        }),
        sys: Sysclk::PLL1_R,
        pll: Some(Pll {
            source: PllSource::HSE,
            prediv: PllPreDiv::DIV2, // 8MHz / 2 = 4MHz (PLL1/SAI 共用 PLLM)
            mul: PllMul::MUL40,
            divp: None,
            divq: Some(PllQDiv::DIV4), // VCO 160MHz / 4 = 40MHz -> SDMMC1 内核时钟
            divr: Some(PllRDiv::DIV2),
        }),
        ls: LsConfig::default_lse(), // LSE 32.768kHz 供 RTC
        // PLLSAI1: 4MHz * 48 = 192MHz, Q=/4 -> 48MHz 供 USB/SDMMC/RNG
        pllsai1: Some(Pll {
            source: PllSource::HSE,
            prediv: PllPreDiv::DIV2,
            mul: PllMul::MUL48,
            divp: None,
            divq: Some(PllQDiv::DIV4),
            divr: None,
        }),
        // PLLSAI2: 4MHz * 79 = 316MHz, P=/7 -> 45.142857MHz 供 SAI1
        pllsai2: Some(Pll {
            source: PllSource::HSE,
            prediv: PllPreDiv::DIV2,
            mul: PllMul::MUL79,
            divp: Some(PllPDiv::DIV7),
            divq: None,
            divr: None,
        }),
        ..RccConfig::new()
    };
    // USB OTG FS/SDMMC/RNG 的 48MHz 时钟选择 PLLSAI1_Q
    config.rcc.mux.clk48sel = embassy_stm32::rcc::mux::Clk48sel::PLLSAI1_Q;
    // ADC 内核时钟选择 SYSCLK (80MHz, ADC 内部再分频)
    config.rcc.mux.adcsel = embassy_stm32::rcc::mux::Adcsel::SYS;
    // SAI1 音频时钟选择 PLLSAI2_P
    config.rcc.mux.sai1sel = embassy_stm32::rcc::mux::Sai1sel::PLLSAI2_P;
    let p = embassy_stm32::init(config);
    // RAM2 .ram2 NOLOAD 段启动清零 (JPEG/音频静态缓冲由链接器分配在 RAM2)
    ram2::clear_all();

    // RNG 硬件随机数: 生成 TCP 随机种子并打印样例
    let mut rng = Rng::new(p.RNG, RngIrqs);
    let rng_seed = rng.next_u64();
    let rng_sample = rng.next_u32();
    defmt::info!("RNG: seed={=u64:#x} sample={=u32:#x}", rng_seed, rng_sample);

    // RTC: LSE 时钟, 内部保存 UTC; 首次上电设占位时间, 之后复位保持走时,
    // 联网后由桌面端通过 TCP $TIME,<unix_utc> 校准
    let (mut rtc, rtc_time) = Rtc::new(p.RTC, Default::default());
    let need_set = match rtc_time.now() {
        Ok(dt) => dt.year() < 2024,
        Err(_) => true,
    };
    if need_set {
        if let Ok(dt) = DateTime::from(2026, 12, 20, DayOfWeek::Sunday, 12, 0, 0, 0) {
            let _ = rtc.set_datetime(dt);
        }
    }
    if let Ok(dt) = rtc_time.now() {
        defmt::info!(
            "RTC UTC: {=u16}-{=u8:02}-{=u8:02} {=u8:02}:{=u8:02}:{=u8:02} (set={})",
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second(),
            need_set
        );
    } else {
        defmt::warn!("RTC: read failed");
    }

    // RGB LED (共阳极, 低电平点亮): PE7=红 PE8=绿 PE9=蓝, 初始高电平全灭
    let mut red = Output::new(p.PE7, Level::High, Speed::Low);
    let mut green = Output::new(p.PE8, Level::High, Speed::Low);
    let mut blue = Output::new(p.PE9, Level::High, Speed::Low);
    // 有源蜂鸣器 PB2 高电平响: 默认拉低保持静音, 仅蜂鸣器页遥控 PLAY 触发 120ms
    let beep = Output::new(p.PB2, Level::Low, Speed::Low);

    // LCD: SPI3 (PB3=SCK, PB5=MOSI), DC=PB4, RST=PB6, CS=PD7, 背光=PB7
    let mut spi_cfg = SpiConfig::default();
    spi_cfg.frequency = Hertz(40_000_000);
    let spi = Spi::new_blocking_txonly(p.SPI3, p.PB3, p.PB5, spi_cfg);
    let mut lcd = Lcd::new(spi, p.PB4, p.PD7, p.PB6, p.PB7);
    lcd.init().await;
    // lcd.init() 结束时会清成白屏; 立刻切黑并显示启动提示, 后续初始化/联网期间不再白屏
    lcd.fill_rect(0, 0, LCD_WIDTH - 1, LCD_HEIGHT - 1, COLOR_BLACK);
    boot_begin(&mut lcd);
    boot_item(&mut lcd, 0, "LCD ST7789", "OK", COLOR_GREEN);
    defmt::info!("LCD init done");

    // ICM20608 I2C bit-bang: PC0=SCL, PC1=SDA (AD0 板上接地 -> 0x68)
    // I2C bit-bang: PC0/PC1 共享给 ICM20608 + AP3216C, PD6=SCL2 + PC1 给 AHT10
    let mut i2c = BitI2c::new_dual(p.PC0, p.PD6, p.PC1);
    let mut imu = Icm20608::new();
    let id = imu.who_am_i(&mut i2c);
    let imu_ok = imu.init(&mut i2c);
    defmt::info!(
        "ICM20608 who_am_i = {=u8:#x}, init ok = {}",
        id.unwrap_or(0),
        imu_ok
    );
    boot_item(
        &mut lcd,
        1,
        "ICM20608",
        if imu_ok { "OK" } else { "ERR" },
        if imu_ok { COLOR_GREEN } else { COLOR_RED },
    );

    let mut aht = Aht10::new();
    let aht_ok = aht.init(&mut i2c);
    defmt::info!("AHT10 init ok={}", aht_ok);
    boot_item(
        &mut lcd,
        2,
        "AHT10",
        if aht_ok { "OK" } else { "ERR" },
        if aht_ok { COLOR_GREEN } else { COLOR_YELLOW },
    );

    let mut ap = Ap3216c::new();
    let ap_ok = ap.init(&mut i2c);
    defmt::info!("AP3216C init ok={}", ap_ok);
    boot_item(
        &mut lcd,
        3,
        "AP3216C",
        if ap_ok { "OK" } else { "ERR" },
        if ap_ok { COLOR_GREEN } else { COLOR_YELLOW },
    );

    // ES8388 音频供电 (PA15 高有效) + 初始化 (与 AP3216C/ICM20608 共用 PC0/PC1)
    boot_item(&mut lcd, 4, "ES8388", "...", COLOR_YELLOW);
    let mut audio_pwr = Output::new(p.PA15, Level::Low, Speed::High);
    audio_pwr.set_low();
    Timer::after(Duration::from_millis(4)).await;
    audio_pwr.set_high();
    Timer::after(Duration::from_millis(80)).await;
    let es_ok = es8388::init(&mut i2c);
    if es_ok {
        let vol = AUDIO_VOLUME.load(Ordering::Relaxed);
        let _ = es8388::set_volume(&mut i2c, vol);
        defmt::info!("ES8388 init ok (vol={})", vol as u32);
    } else {
        defmt::warn!("ES8388 init failed (I2C no ack?)");
    }
    boot_item(
        &mut lcd,
        4,
        "ES8388",
        if es_ok { "OK" } else { "ERR" },
        if es_ok { COLOR_GREEN } else { COLOR_RED },
    );

    // 红外接收: PB1 = TIM3_CH4 (AF2) 输入捕获, NEC 38kHz 解码
    let mut ir_pin = embassy_stm32::gpio::Flex::new(p.PB1);
    ir_pin.set_as_af_unchecked(2, embassy_stm32::gpio::AfType::input(Pull::Up));
    ir::init(embassy_stm32::timer::low_level::Timer::new(p.TIM3));
    core::mem::forget(ir_pin);
    defmt::info!("IR receiver init: PB1=TIM3_CH4 input capture");
    boot_item(&mut lcd, 5, "IR RX", "OK", COLOR_GREEN);

    // ADC1 内部通道: VREFINT + 内部温度传感器
    let mut adc = Adc::new(p.ADC1);
    let mut vref_ch = adc.enable_vrefint();
    let mut temp_ch = adc.enable_temperature();
    cortex_m::asm::delay(10_000); // 内部参考/温度传感器稳定 >10us
    let _ = (&mut vref_ch, &mut temp_ch);
    let ts_cal1 = unsafe { core::ptr::read_volatile(0x1FFF_75A8 as *const u16) } as u32;
    let ts_cal2 = unsafe { core::ptr::read_volatile(0x1FFF_75CA as *const u16) } as u32;
    let vref_cal = unsafe { core::ptr::read_volatile(0x1FFF_75AA as *const u16) } as u32;
    defmt::info!(
        "ADC cal: vref_cal={} ts_cal1={} ts_cal2={}",
        vref_cal,
        ts_cal1,
        ts_cal2
    );

    // DAC1 CH1 -> PA4 (DAC_OUT1)
    let mut dac = DacChannel::new_blocking::<embassy_stm32::peripherals::DAC1, Ch1>(p.DAC1, p.PA4);
    dac.set(Value::Bit12Right(0));
    defmt::info!("ADC1 VREFINT/TEMP and DAC1 PA4 init");

    // TIM4: 10kHz 计数, ARR=2499 -> 4Hz 更新中断 (4 次累加 1Hz 计数; 实验8)
    let mut tim4 = embassy_stm32::timer::low_level::Timer::new(p.TIM4);
    tim4.set_counting_mode(embassy_stm32::timer::low_level::CountingMode::EdgeAlignedUp);
    tim4.set_tick_freq(Hertz(10_000));
    tim4.set_max_compare_value(2499u16); // 10kHz / 2500 = 4Hz 更新中断 (4 次 = 1Hz 计数)
    tim4.enable_update_interrupt(true);
    let _ = tim4.clear_update_interrupt();
    tim4.start();
    TIM4::unpend();
    unsafe { TIM4::enable() };
    core::mem::forget(tim4);
    defmt::info!("TIM4 1Hz interrupt started");
    boot_item(&mut lcd, 6, "ADC/DAC/TIM", "OK", COLOR_GREEN);

    // 串口调试/USMART: USART1 TX (PA9), 115200 8N1 -> ST-Link VCP / USB-TTL
    let mut uart_cfg = UartConfig::default(); // baudrate = 115200
    uart_cfg.rx_pull = Pull::Up;
    let uart = match Uart::new_blocking(p.USART1, p.PA10, p.PA9, uart_cfg) {
        Ok(u) => u,
        Err(_) => {
            defmt::error!("USART1 init failed");
            loop {
                Timer::after(Duration::from_secs(1)).await;
            }
        }
    };
    let (mut uart, _uart_rx) = uart.split();
    console::init();
    defmt::info!("USART1 debug console ready at 115200 (RX=PA10 TX=PA9)");
    boot_item(&mut lcd, 7, "USART1", "OK", COLOR_GREEN);

    defmt::info!("WiFi: onboard AP6181 (BCM43362) on SDMMC1, WICED driver");

    // W25Q128 QSPI Flash: PE10=CLK, PE11=CS, PE12-15=IO0-3
    boot_item(&mut lcd, 8, "W25Q128", "...", COLOR_YELLOW);
    let qspi = w25q128::init_qspi(p.QUADSPI, p.PE12, p.PE13, p.PE14, p.PE15, p.PE10, p.PE11);
    let mut flash = W25q128::new(qspi);
    let fid = flash.read_id();
    let flash_ok = fid == [0xEF, 0x40, 0x18];
    defmt::info!(
        "flash jedec: {=u8:#x} {=u8:#x} {=u8:#x}",
        fid[0],
        fid[1],
        fid[2]
    );
    defmt::info!("font_zh probe (boot) -> ready={}", font_zh::probe());
    {
        let mut hdr_pre = [0u8; 8];
        flash.read(0x180000, &mut hdr_pre);
        defmt::info!("wifi_image pre-test @0x180000: {=[u8]:#x}", &hdr_pre[..]);
    }
    let flash_rw_ok = {
        let mut buf = [0u8; 64];
        for i in 0..buf.len() {
            buf[i] = (i.wrapping_mul(7)) as u8;
        }
        flash.erase_sector(0x100000); // 用 1MB 处的扇区做测试
        flash.wait_ready();
        flash.write(0x100000, &buf);
        flash.wait_ready();
        let mut rb = [0u8; 64];
        flash.read(0x100000, &mut rb);
        let ok = buf == rb;
        defmt::info!("flash roundtrip ok={}", ok);
        flash.erase_sector(0x100000);
        flash.wait_ready();
        ok
    };

    // 检查 W25Q128 的 wifi_image 分区 (偏移 1.5MB, 512KB) 是否已有工厂固件 (RBL 镜像)
    {
        let mut hdr = [0u8; 16];
        flash.read(0x180000, &mut hdr);
        defmt::info!("wifi_image @0x180000: {=[u8]:#x}", &hdr[..]);
    }
    {
        let mut fb = LineBuf::new();
        let _ = core::fmt::write(
            &mut fb,
            format_args!(
                "{:02X}{:02X}{:02X} {}",
                fid[0],
                fid[1],
                fid[2],
                if flash_rw_ok { "OK" } else { "RW!" }
            ),
        );
        boot_item(
            &mut lcd,
            8,
            "W25Q128",
            fb.as_str(),
            if flash_ok && flash_rw_ok {
                COLOR_GREEN
            } else {
                COLOR_YELLOW
            },
        );
    }

    // TF/SD 卡 (SPI1: PA5=SCK, PA6=MISO, PA7=MOSI; PC3=CS)
    let mut info = SysInfo {
        imu_ok,
        flash_ok,
        flash_id: fid,
        flash_rw_ok,
        sd_ok: false,
        sd_type: 0,
        sd_sectors: 0,
        cfg_ok: false,
        fw_status: FW_UNKNOWN,
    };
    let mut node_cfg = NodeConfig::new();
    let mut sd_spi_cfg = SpiConfig::default();
    sd_spi_cfg.frequency = Hertz(400_000);
    sd_spi_cfg.miso_pull = Pull::Up;
    let sd_spi = Spi::new_blocking(p.SPI1, p.PA5, p.PA7, p.PA6, sd_spi_cfg);
    let sd_cs = Output::new(p.PC3, Level::High, Speed::High);
    let mut sd = SdCard::new(sd_spi, sd_cs);
    boot_item(&mut lcd, 9, "TF Card", "...", COLOR_YELLOW);
    let sd_ok = sd.init();
    defmt::info!(
        "SD init ok={}, type={=u8:#x}, sectors={} ({} MB)",
        sd_ok,
        sd.card_type,
        sd.sector_count,
        (sd.sector_count as u64 * 512) / (1024 * 1024)
    );
    if sd_ok {
        handle_sd_mounted(&mut sd, &mut flash, &mut info, &mut node_cfg);
    } else {
        defmt::info!("TF: no card detected at boot");
    }
    if info.sd_ok {
        let mut tb = LineBuf::new();
        let mb = (info.sd_sectors as u64 * 512) / (1024 * 1024);
        let _ = core::fmt::write(&mut tb, format_args!("OK {}MB", mb));
        boot_item(&mut lcd, 9, "TF Card", tb.as_str(), COLOR_GREEN);
    } else {
        boot_item(&mut lcd, 9, "TF Card", "NO CARD", COLOR_YELLOW);
    }
    // TF 卡由主循环热插拔检测和 USB MSC 任务共享
    let sd_mutex: &'static SdMutex = SD_CARD_CELL.init(Mutex::new(sd));

    // 应用 pandora.cfg 中的时区设置 (默认 UTC+8)
    TZ_OFFSET_HOURS.store(node_cfg.tz_offset_hours as i32, Ordering::Relaxed);

    // 实验扩展模块初始化: PWM / DMA / IR TX / 内部 Flash EEPROM / DSP
    boot_item(&mut lcd, 10, "Exp Modules", "...", COLOR_YELLOW);
    pwm::init(p.TIM5, p.PA0, p.PA1);
    let mut dma_tester = dma_test::DmaTester::new();
    let mut ir_tx_dev = ir_tx::IrTx::new(p.PB0);
    let mut internal_flash: Flash<'static, FlashBlocking> = Flash::new_blocking(p.FLASH);
    if let Some((len, data)) = eeprom::read(&mut internal_flash) {
        let lb = eeprom::format_text(len, &data);
        defmt::info!("EEPROM: len={} data={}", len as u32, lb.as_str());
    } else {
        defmt::info!("EEPROM: empty");
    }
    let dsp0 = dsp::run_preset(0);
    defmt::info!(
        "DSP: fft={}us peak={}/{}Hz/{} fir_ok={}",
        dsp0.fft_us,
        dsp0.peaks[0].bin,
        dsp0.peaks[0].freq_hz,
        dsp0.peaks[0].mag,
        dsp0.fir_ok
    );
    boot_item(&mut lcd, 10, "Exp Modules", "OK", COLOR_GREEN);

    // AP6181 WiFi 硬件初始化 (PD1 上电 + SDIO + WICED 固件加载)；
    // 只做本地初始化，扫描/连接改为主界面 NET 页 KEY1 或 `wifi join` 触发，
    // 因此网络未连接时也能立即进入主界面。
    boot_item(&mut lcd, 11, "WiFi AP6181", "...", COLOR_YELLOW);
    let mut wifi_reg_on = Output::new(p.PD1, Level::Low, Speed::Low);
    Timer::after(Duration::from_millis(1000)).await;
    wifi_reg_on.set_high();
    Timer::after(Duration::from_millis(500)).await;

    wiced::init_heap();
    let sdmmc = SDMMC_CELL.init(Sdmmc::new_4bit(
        p.SDMMC1,
        p.DMA2_CH4,
        ApSdIrqs,
        p.PC12,
        p.PD2,
        p.PC8,
        p.PC9,
        p.PC10,
        p.PC11,
        SdmmcConfig::default(),
    ));
    let sdio_ok = match wiced::init_sdio(sdmmc).await {
        Ok((cccr, fbr)) => {
            defmt::info!("AP6181 SDIO ready: CCCR={=u8:#x} FBR1={=u8:#x}", cccr, fbr);
            true
        }
        Err(e) => {
            defmt::error!("AP6181 SDIO init failed: {:?}", e);
            false
        }
    };
    let mut wr = -1;
    if sdio_ok {
        defmt::info!("AP6181: wifi_init (firmware download + bus init)...");
        wr = wiced::wifi_init();
        defmt::info!("AP6181: wifi_init -> {}", wr);
    }
    let mut net_stack: Option<&'static mut net::NetStack> = None;
    let mut wifi_mac = [0u8; 6];
    let mut have_wifi_mac = false;
    if wr == 0 {
        WIFI_STATE.store(WIFI_ST_READY, Ordering::Relaxed);
        if let Some(mac) = wiced::sta_get_mac() {
            wifi_mac = mac;
            have_wifi_mac = true;
            for i in 0..6 {
                WIFI_MAC[i].store(mac[i], Ordering::Relaxed);
            }
            WIFI_MAC_VALID.store(true, Ordering::Relaxed);
            defmt::info!(
                "AP6181 MAC: {=u8:#x}:{=u8:#x}:{=u8:#x}:{=u8:#x}:{=u8:#x}:{=u8:#x}",
                mac[0],
                mac[1],
                mac[2],
                mac[3],
                mac[4],
                mac[5]
            );
        }
        boot_item(&mut lcd, 11, "WiFi AP6181", "OK", COLOR_GREEN);
    } else {
        WIFI_STATE.store(WIFI_ST_INIT_FAIL, Ordering::Relaxed);
        WIFI_LAST_ERR.store(wr, Ordering::Relaxed);
        let mut fb = LineBuf::new();
        let _ = core::fmt::write(&mut fb, format_args!("FAIL {}", wr));
        boot_item(&mut lcd, 11, "WiFi AP6181", fb.as_str(), COLOR_YELLOW);
    }
    let wifi_hw_ok = wr == 0 && have_wifi_mac;

    // 硬件初始化完成: 绘制主界面并立即进入主循环 (不等待网络连接)
    let mut page: u8 = PAGE_IMU;
    lcd.fill_rect(0, 0, LCD_WIDTH - 1, LCD_HEIGHT - 1, COLOR_BLACK);
    draw_header(&mut lcd, page, &rtc_time);
    draw_page(
        &mut lcd,
        page,
        &info,
        &node_cfg,
        LED_ENABLED.load(Ordering::Relaxed),
    );
    draw_footer(&mut lcd, page);
    defmt::info!("UI initial frame drawn");

    // USB OTG FS 复合设备: TF 卡 MSC + CDC ACM 命令行
    usb_app::start(p.USB_OTG_FS, p.PA12, p.PA11, sd_mutex);

    // 按键: KEY0=PD10 (下一页), KEY1=PD9 (当前页动作), KEY2=PD8 (上一页), 使用 EXTI 中断
    let key0 = ExtiInput::new(p.PD10, p.EXTI10, Pull::Up, KeyIrqs);
    let key1 = ExtiInput::new(p.PD9, p.EXTI9, Pull::Up, KeyIrqs);
    let key2 = ExtiInput::new(p.PD8, p.EXTI8, Pull::Up, KeyIrqs);

    // 看门狗在启动/网络初始化完成后启动: IWDG 5s, WWDG 20ms(窗口 2ms), 独立任务 5ms 喂狗
    let mut iwdg = IndependentWatchdog::new(p.IWDG, 5_000_000);
    iwdg.unleash();
    let wwdg = WindowWatchdog::new(p.WWDG, 25_000, 0);
    WWDG_ACTIVE.store(true, Ordering::Relaxed);
    defmt::info!("WDT: IWDG started (5s), WWDG started (25ms)");

    // WK_UP(PC13) 上升沿 EXTI 唤醒任务 + EXTI 按键任务 + WWDG 喂狗任务
    let wkup = ExtiInput::new(p.PC13, p.EXTI13, Pull::Down, KeyIrqs);
    sp.spawn(wkup_task(wkup).unwrap());
    sp.spawn(key_exti_task(key0, 1).unwrap());
    sp.spawn(key_exti_task(key1, 2).unwrap());
    sp.spawn(key_exti_task(key2, 4).unwrap());
    sp.spawn(wwdg_task(wwdg).unwrap());
    sp.spawn(beep_task(beep).unwrap());
    sp.spawn(
        audio::audio_task(
            p.SAI1, p.PE2, p.PE3, p.PE4, p.PE5, p.PE6, p.DMA2_CH1, p.DMA2_CH2, sd_mutex,
        )
        .unwrap(),
    );

    const VALUE_X: u16 = 136;

    // 启动/联网等待阶段结束, RGB 由 TIM4 中断改为 1Hz 闪烁
    BOOT_LED_ACTIVE.store(false, Ordering::Relaxed);
    red.set_high();
    green.set_high();
    blue.set_high();

    // 主循环: 按键扫描 + 周期读取 IMU 刷新屏幕/遥测 + TF 卡热插拔检测
    let mut loops: u32 = 0;
    let mut sd_miss: u8 = 0;
    let mut last_rtc_sec: u8 = 0xFF;
    let mut tick: u32 = 0;
    let mut aht_wait_ticks: u8 = 0;
    let mut last_activity = Instant::now();
    let mut last_wkup: u32 = 0;
    let mut wake_suppress: u8 = 0;
    let mut last_usb_active = false;
    let mut boot_tlm_sent = false;
    let mut img_load_needed = false;
    let mut cmd_buf = [0u8; 96];
    let mut cmd_len = 0usize;
    let mut last_was_cr = false;
    loop {
        // 喂独立看门狗
        iwdg.pet();
        // 实验9 PWM 自动扫描推进 (内部仅在启用扫描时写 CCR)
        pwm::tick();
        // 按需连接 WiFi (NET 页 KEY1 或 `wifi join` 命令触发)，启动阶段不再阻塞等待联网
        if WIFI_JOIN_REQ.swap(false, Ordering::Relaxed) {
            if wifi_hw_ok && node_cfg.valid() {
                WIFI_STATE.store(WIFI_ST_JOINING, Ordering::Relaxed);
                let mut joined = false;
                defmt::info!("AP6181: WiFi join requested");
                for attempt in 0..2u32 {
                    let t0 = net::now_ms();
                    let sr = wiced::scan_start();
                    defmt::info!(
                        "AP6181: join attempt {}/2 scan_start -> {}",
                        attempt + 1,
                        sr
                    );
                    let mut found = false;
                    if sr == 0 && wiced::scan_wait(4000) {
                        let cnt = wiced::scan_count();
                        if let Some(ap) = wiced::scan_find(node_cfg.ssid_str()) {
                            found = true;
                            defmt::info!(
                                "AP6181: AP ch={} sec={=i32:#x} rssi={} bssid={=[u8]:#x} ({} results)",
                                ap.channel,
                                ap.security,
                                ap.rssi,
                                &ap.bssid[..],
                                cnt as u32
                            );
                            let jr = wiced::sta_join_at(
                                node_cfg.ssid_str(),
                                node_cfg.pass_str(),
                                ap.security,
                                ap.bssid,
                                ap.channel,
                            );
                            let (ev, evcnt) = wiced::last_event();
                            defmt::info!(
                                "AP6181: join -> {} event={} evcnt={} elapsed={}ms",
                                jr,
                                ev,
                                evcnt,
                                net::now_ms().wrapping_sub(t0)
                            );
                            if jr == 0 {
                                joined = true;
                                break;
                            }
                        }
                    }
                    if !found {
                        defmt::warn!(
                            "AP6181: attempt {} failed (scan done or AP not found)",
                            attempt + 1
                        );
                    }
                    Timer::after(Duration::from_millis(300)).await;
                }
                if joined {
                    WIFI_STATE.store(WIFI_ST_JOINED, Ordering::Relaxed);
                    WIFI_LAST_ERR.store(0, Ordering::Relaxed);
                    if net_stack.is_none() && have_wifi_mac && node_cfg.valid() {
                        let seed = rng_seed;
                        net_stack = Some(net::NetStack::new(
                            wifi_mac,
                            node_cfg.server_host_str(),
                            node_cfg.server_port,
                            node_cfg.dns_server_str(),
                            seed,
                            node_cfg.hostname_str(),
                            node_cfg.ntp_server_str(),
                        ));
                    }
                    defmt::info!("AP6181: WiFi joined (NET stack active)");
                } else {
                    WIFI_STATE.store(WIFI_ST_READY, Ordering::Relaxed);
                    WIFI_LAST_ERR.store(-2, Ordering::Relaxed);
                    defmt::warn!("AP6181: WiFi join failed (press NET KEY1 to retry)");
                }
                if page == PAGE_NET {
                    draw_footer(&mut lcd, page);
                    update_net_dynamic(&mut lcd, &node_cfg);
                }
                last_activity = Instant::now();
            } else {
                defmt::warn!("AP6181: WiFi join ignored (hardware/config not ready)");
            }
        }

        // USB MSC 连接状态变化通过 TCP 遥测上报 (UART1 仅保留调试命令行)
        let usb_now = usb_msc::USB_ACTIVE.load(Ordering::Relaxed);
        if usb_now != last_usb_active {
            last_usb_active = usb_now;
            if let Some(net) = net_stack.as_deref_mut() {
                let _ = net.send(if usb_now {
                    b"$LOG,USB,active=1\r\n"
                } else {
                    b"$LOG,USB,active=0\r\n"
                });
            }
        }

        // 每秒刷新标题栏时间
        if let Ok(dt) = rtc_time.now() {
            if dt.second() != last_rtc_sec {
                last_rtc_sec = dt.second();
                show_header_time(&mut lcd, &rtc_time);
            }
        }

        // 读取 EXTI 按键事件 (key_task 已做 30ms 消抖) 与 WK_UP 事件
        let mut kev = KEY_EVENTS.swap(0, Ordering::Relaxed);
        let wk = WKUP_COUNT.load(Ordering::Relaxed);
        let mut wk_pressed = false;
        if wk != last_wkup {
            last_wkup = wk;
            wk_pressed = true;
        }
        if wake_suppress > 0 {
            wake_suppress -= 1;
            kev = 0;
            wk_pressed = false;
        }
        let mut activity = kev != 0 || wk_pressed;
        let page_before = page;
        let mut page_changed = false;
        let mut led_changed = false;
        let mut footer_changed = false;

        // USMART 风格串口命令行 (USART1 RX/TX 115200 + USB CDC ACM，中断/环形缓冲，回车执行)
        for _ in 0..64 {
            let next_byte = if let Some(b) = console::poll_byte() {
                Some((b, false))
            } else if let Some(b) = usb_cdc::poll_byte() {
                Some((b, true))
            } else {
                None
            };
            if let Some((b, from_usb)) = next_byte {
                // 任意命令行输入/执行都视为活动，避免串口操作期间 20s 超时进入待机
                activity = true;
                if b == b'\r' || b == b'\n' {
                    if b == b'\n' && last_was_cr {
                        last_was_cr = false;
                        continue;
                    }
                    last_was_cr = b == b'\r';
                    shell::echo_bytes(&mut uart, from_usb, b"\r\n");
                    if cmd_len > 0 {
                        let line = core::str::from_utf8(&cmd_buf[..cmd_len]).unwrap_or("");
                        defmt::info!("USMART: {}", line);
                        let mut ctx = shell::ShellCtx {
                            uart: &mut uart,
                            i2c: &mut i2c,
                            dac: &mut dac,
                            red: &mut red,
                            green: &mut green,
                            blue: &mut blue,
                            lcd: &mut lcd,
                            sd_mutex,
                            net_stack: &mut net_stack,
                            info: &mut info,
                            page: &mut page,
                            page_changed: &mut page_changed,
                            footer_changed: &mut footer_changed,
                            led_changed: &mut led_changed,
                            from_usb,
                            flash: &mut internal_flash,
                            dma: &mut dma_tester,
                            ir_tx: &mut ir_tx_dev,
                        };
                        shell::execute(&mut ctx, line).await;
                        cmd_len = 0;
                    }
                } else if b == 8 || b == 127 {
                    last_was_cr = false;
                    if cmd_len > 0 {
                        cmd_len -= 1;
                        shell::echo_bytes(&mut uart, from_usb, b"\x08 \x08");
                    }
                } else if (0x20..=0x7e).contains(&b) {
                    last_was_cr = false;
                    if cmd_len < cmd_buf.len() {
                        cmd_buf[cmd_len] = b;
                        cmd_len += 1;
                        let echo = [b];
                        shell::echo_bytes(&mut uart, from_usb, &echo);
                    }
                } else {
                    last_was_cr = false;
                }
            } else {
                break;
            }
        }
        if cmd_len > 0 {
            activity = true;
        }

        if kev & 1 != 0 {
            let target = (page + 1) % PAGE_COUNT;
            request_page(&mut page, &mut page_changed, target);
        }
        if kev & 4 != 0 {
            let target = if page == 0 { PAGE_COUNT - 1 } else { page - 1 };
            request_page(&mut page, &mut page_changed, target);
        }
        // KEY1: 当前页面开关/触发功能
        if kev & 2 != 0 {
            footer_changed = true;
            match page {
                PAGE_IMU => {
                    let now = !IMU_TELEMETRY_ENABLED.load(Ordering::Relaxed);
                    IMU_TELEMETRY_ENABLED.store(now, Ordering::Relaxed);
                    defmt::info!("KEY1: IMU telemetry -> {}", if now { "ON" } else { "OFF" });
                }
                PAGE_SYS => {
                    let now = !LED_ENABLED.load(Ordering::Relaxed);
                    LED_ENABLED.store(now, Ordering::Relaxed);
                    apply_rgb(
                        &mut red,
                        &mut green,
                        &mut blue,
                        now,
                        LED_MODE.load(Ordering::Relaxed),
                    );
                    led_changed = true;
                    defmt::info!("KEY1: RGB LED -> {}", if now { "ON" } else { "OFF" });
                }
                PAGE_NET => {
                    let st = WIFI_STATE.load(Ordering::Relaxed);
                    if st == WIFI_ST_JOINED || st == WIFI_ST_TCP {
                        if let Some(net) = net_stack.as_deref_mut() {
                            net.request_ntp_sync();
                            defmt::info!("KEY1: NTP sync requested");
                        } else {
                            defmt::warn!("KEY1: NTP sync ignored (network not ready)");
                        }
                    } else if st == WIFI_ST_READY {
                        WIFI_JOIN_REQ.store(true, Ordering::Relaxed);
                        defmt::info!("KEY1: WiFi join requested");
                    } else if st == WIFI_ST_JOINING {
                        defmt::info!("KEY1: WiFi already joining");
                    } else {
                        defmt::warn!("KEY1: WiFi join ignored (state={})", st as u32);
                    }
                }
                PAGE_DIAG => {
                    let now = !DAC_ENABLED.load(Ordering::Relaxed);
                    DAC_ENABLED.store(now, Ordering::Relaxed);
                    if !now {
                        dac.set(Value::Bit12Right(0));
                        DAC_LAST.store(0, Ordering::Relaxed);
                    }
                    defmt::info!("KEY1: DAC -> {}", if now { "ON" } else { "OFF" });
                    if page == PAGE_DIAG {
                        update_diag_dynamic(&mut lcd);
                    }
                }
                PAGE_IR => {
                    ir::reset_stats();
                    defmt::info!("KEY1: IR stats cleared");
                    if page == PAGE_IR {
                        update_ir_dynamic(&mut lcd);
                    }
                }
                PAGE_BUZZ => {
                    if trigger_beep() {
                        defmt::info!("KEY1: BEEP 120ms trigger");
                    }
                }
                PAGE_ZH => {
                    let s = ZH_STYLE.load(Ordering::Relaxed) ^ 1;
                    ZH_STYLE.store(s, Ordering::Relaxed);
                    defmt::info!("KEY1: ZH style -> {}", s);
                    if page == PAGE_ZH {
                        draw_zh_page(&mut lcd);
                    }
                }
                PAGE_IMG => {
                    let idx = (IMG_INDEX.load(Ordering::Relaxed) + 1) % IMG_PATHS.len() as u8;
                    IMG_INDEX.store(idx, Ordering::Relaxed);
                    img_load_needed = true;
                    defmt::info!("KEY1: image index -> {}", idx as u32);
                }
                PAGE_PLAY => {
                    let st = audio::state();
                    if st == audio::STATE_PLAYING || st == audio::STATE_PAUSED {
                        let _ = audio::send(audio::AudioCmd::TogglePause);
                        defmt::info!("KEY1: audio pause toggle");
                    } else if info.sd_ok {
                        if es8388::configure_playback(
                            &mut i2c,
                            AUDIO_VOLUME.load(Ordering::Relaxed),
                        ) {
                            let t = audio::track();
                            let _ = audio::send(audio::AudioCmd::StartPlay(t));
                            defmt::info!("KEY1: audio play track={}", t);
                        } else {
                            defmt::warn!("KEY1: ES8388 playback config failed");
                        }
                    } else {
                        defmt::warn!("KEY1: play ignored (TF not ready)");
                    }
                }
                PAGE_REC => {
                    let st = audio::state();
                    if st == audio::STATE_RECORDING {
                        let _ = audio::send(audio::AudioCmd::StopRecord);
                        defmt::info!("KEY1: record stop/save");
                    } else if st == audio::STATE_PLAYING || st == audio::STATE_PAUSED {
                        let _ = audio::send(audio::AudioCmd::Stop);
                        defmt::info!("KEY1: stop last recording playback");
                    } else if info.sd_ok {
                        if es8388::configure_record(&mut i2c) {
                            let _ = audio::send(audio::AudioCmd::StartRecord);
                            defmt::info!("KEY1: record start");
                        } else {
                            defmt::warn!("KEY1: ES8388 record config failed");
                        }
                    } else {
                        defmt::warn!("KEY1: record ignored (TF not ready)");
                    }
                }
                PAGE_PWM => {
                    if pwm::sweeping() {
                        pwm::off();
                        defmt::info!("KEY1: PWM sweep OFF");
                    } else {
                        pwm::start_sweep();
                        defmt::info!("KEY1: PWM sweep ON");
                    }
                    update_pwm_dynamic(&mut lcd);
                }
                PAGE_DMA => {
                    let (ok, us) = dma_tester.run(64);
                    defmt::info!("KEY1: DMA 64B ok={} us={}", ok, us);
                    update_dma_dynamic(&mut lcd);
                }
                PAGE_IRTX => {
                    ir_tx_dev.send_nec(0, 162, 0);
                    defmt::info!("KEY1: IR TX POWER key=162");
                    update_irtx_dynamic(&mut lcd);
                }
                PAGE_EEPROM => {
                    let seq = EE_TEST_SEQ.load(Ordering::Relaxed).wrapping_add(1);
                    EE_TEST_SEQ.store(seq, Ordering::Relaxed);
                    let mut sb = LineBuf::new();
                    let _ =
                        core::fmt::write(&mut sb, format_args!("PANDORA EEPROM {:02}", seq % 100));
                    match eeprom::write(&mut internal_flash, sb.as_bytes()) {
                        Ok(len) => defmt::info!(
                            "KEY1: EEPROM write len={} text={}",
                            len as u32,
                            sb.as_str()
                        ),
                        Err(()) => defmt::warn!("KEY1: EEPROM write failed"),
                    }
                    update_eeprom_dynamic(&mut lcd);
                }
                PAGE_DSP => {
                    let r = dsp::run_preset(dsp::preset());
                    defmt::info!(
                        "KEY1: DSP run fft={}us peak_bin={}",
                        r.fft_us,
                        r.peaks[0].bin as u32
                    );
                    update_dsp_dynamic(&mut lcd);
                }
                _ => {}
            }
        }

        // WK_UP: 当前页面第二动作
        if wk_pressed {
            footer_changed = true;
            match page {
                PAGE_IMU => {
                    let now = !IMU_SCALED.load(Ordering::Relaxed);
                    IMU_SCALED.store(now, Ordering::Relaxed);
                    defmt::info!("WK_UP: IMU units -> {}", if now { "SCALED" } else { "RAW" });
                }
                PAGE_SYS => {
                    let m = (LED_MODE.load(Ordering::Relaxed) + 1) % 4;
                    LED_MODE.store(m, Ordering::Relaxed);
                    apply_rgb(
                        &mut red,
                        &mut green,
                        &mut blue,
                        LED_ENABLED.load(Ordering::Relaxed),
                        m,
                    );
                    if page == PAGE_SYS {
                        show_led_row(&mut lcd, 34 + 5 * 21, LED_ENABLED.load(Ordering::Relaxed));
                    }
                    defmt::info!("WK_UP: RGB mode -> {}", led_mode_name(m));
                }
                PAGE_NET => {
                    if let Some(net) = net_stack.as_deref_mut() {
                        if net.send(b"$PING\r\n") {
                            net.poll();
                            defmt::info!("WK_UP: TCP PING sent");
                        } else {
                            defmt::warn!("WK_UP: TCP PING ignored (not connected)");
                        }
                    } else {
                        defmt::warn!("WK_UP: TCP PING ignored (network not ready)");
                    }
                }
                PAGE_DIAG => {
                    if DAC_ENABLED.load(Ordering::Relaxed) {
                        let dv = (DAC_LAST.load(Ordering::Relaxed) + 512) & 0xFFF;
                        dac.set(Value::Bit12Right(dv as u16));
                        DAC_LAST.store(dv, Ordering::Relaxed);
                        defmt::info!("WK_UP: DAC step -> {}", dv);
                        if page == PAGE_DIAG {
                            update_diag_dynamic(&mut lcd);
                        }
                    } else {
                        defmt::warn!("WK_UP: DAC step ignored (DAC off)");
                    }
                }
                PAGE_IR => {
                    let hold = !IR_HOLD.load(Ordering::Relaxed);
                    IR_HOLD.store(hold, Ordering::Relaxed);
                    if page == PAGE_IR {
                        lcd.fill_rect(120, IR_ROW_Y[0], 232, IR_ROW_Y[0] + 15, COLOR_BLACK);
                        lcd.show_string(
                            120,
                            IR_ROW_Y[0],
                            if hold { "HOLD (WK)" } else { "NEC 38kHz" },
                            if hold { COLOR_YELLOW } else { COLOR_GREEN },
                            COLOR_BLACK,
                        );
                        if !hold {
                            update_ir_dynamic(&mut lcd);
                        }
                    }
                    defmt::info!("WK_UP: IR hold -> {}", hold);
                }
                PAGE_BUZZ => {
                    if trigger_beep_ms(500) {
                        defmt::info!("WK_UP: BEEP 500ms");
                    }
                }
                PAGE_ZH => {
                    let sample = (ZH_SAMPLE.load(Ordering::Relaxed) + 1) & 1;
                    ZH_SAMPLE.store(sample, Ordering::Relaxed);
                    if page == PAGE_ZH {
                        draw_zh_page(&mut lcd);
                    }
                    defmt::info!("WK_UP: ZH sample -> {}", sample as u32 + 1);
                }
                PAGE_IMG => {
                    let len = IMG_PATHS.len() as u8;
                    let idx = (IMG_INDEX.load(Ordering::Relaxed) + len - 1) % len;
                    IMG_INDEX.store(idx, Ordering::Relaxed);
                    img_load_needed = true;
                    defmt::info!("WK_UP: prev image -> {}", idx as u32);
                }
                PAGE_PLAY => {
                    let st = audio::state();
                    if st == audio::STATE_PLAYING || st == audio::STATE_PAUSED {
                        let _ = audio::send(audio::AudioCmd::NextTrack);
                        defmt::info!("WK_UP: next audio track");
                    } else {
                        defmt::warn!("WK_UP: next track ignored (not playing)");
                    }
                }
                PAGE_REC => {
                    let st = audio::state();
                    if st == audio::STATE_RECORDING {
                        defmt::warn!("WK_UP: play last ignored (recording)");
                    } else if st == audio::STATE_PLAYING || st == audio::STATE_PAUSED {
                        defmt::warn!("WK_UP: play last ignored (audio busy)");
                    } else if info.sd_ok {
                        if es8388::configure_playback(
                            &mut i2c,
                            AUDIO_VOLUME.load(Ordering::Relaxed),
                        ) {
                            let _ = audio::send(audio::AudioCmd::StartPlayLastRecord);
                            defmt::info!("WK_UP: play last recording");
                        } else {
                            defmt::warn!("WK_UP: ES8388 playback config failed");
                        }
                    } else {
                        defmt::warn!("WK_UP: play last ignored (TF not ready)");
                    }
                }
                PAGE_PWM => {
                    let cur = if pwm::sweeping() { 0 } else { pwm::ch1() };
                    let next = if cur >= 1000 { 0 } else { cur + 100 };
                    pwm::set_ch1(next);
                    defmt::info!("WK_UP: PWM manual ch1={}", next as u32);
                    update_pwm_dynamic(&mut lcd);
                }
                PAGE_DMA => {
                    let (ok, us) = dma_tester.run(128);
                    defmt::info!("WK_UP: DMA 128B ok={} us={}", ok, us);
                    update_dma_dynamic(&mut lcd);
                }
                PAGE_IRTX => {
                    const KEYS: [u8; 6] = [162, 144, 224, 2, 168, 98];
                    let idx = (IR_TX_TEST_IDX.load(Ordering::Relaxed) as usize + 1) % KEYS.len();
                    IR_TX_TEST_IDX.store(idx as u8, Ordering::Relaxed);
                    ir_tx_dev.send_nec(0, KEYS[idx], 0);
                    defmt::info!("WK_UP: IR TX key={}", KEYS[idx] as u32);
                    update_irtx_dynamic(&mut lcd);
                }
                PAGE_EEPROM => {
                    match eeprom::read(&mut internal_flash) {
                        Some((len, _)) => defmt::info!("WK_UP: EEPROM read len={}", len as u32),
                        None => defmt::warn!("WK_UP: EEPROM empty"),
                    }
                    update_eeprom_dynamic(&mut lcd);
                }
                PAGE_DSP => {
                    let next = (dsp::preset() + 1) % 3;
                    let r = dsp::run_preset(next);
                    defmt::info!(
                        "WK_UP: DSP preset={} peak_bin={}",
                        next as u32,
                        r.peaks[0].bin as u32
                    );
                    update_dsp_dynamic(&mut lcd);
                }
                _ => {}
            }
        }

        // 红外遥控按键映射
        if let Some(ev) = ir::scan() {
            activity = true;
            defmt::info!(
                "IR key={=u8} (0x{=u8:02X}) nec_cmd=0x{=u8:02X} addr=0x{=u8:02X} sym={} rep={}",
                ev.key,
                ev.key,
                ev.nec_cmd,
                ev.addr,
                ev.symbol,
                ev.repeat
            );
            if ev.repeat == 0 {
                match ev.key {
                    162 => {
                        // POWER: RGB 灯开关
                        let now = !LED_ENABLED.load(Ordering::Relaxed);
                        LED_ENABLED.store(now, Ordering::Relaxed);
                        apply_rgb(
                            &mut red,
                            &mut green,
                            &mut blue,
                            now,
                            LED_MODE.load(Ordering::Relaxed),
                        );
                        led_changed = true;
                    }
                    98 | 34 => {
                        // UP / LEFT: 上一页
                        let target = if page == 0 { PAGE_COUNT - 1 } else { page - 1 };
                        request_page(&mut page, &mut page_changed, target);
                    }
                    168 | 194 => {
                        // DOWN / RIGHT: 下一页
                        let target = (page + 1) % PAGE_COUNT;
                        request_page(&mut page, &mut page_changed, target);
                    }
                    224 => {
                        // VOL-: 音量 -2 (约 -2dB)
                        adjust_volume(&mut i2c, -2);
                        footer_changed = true;
                        if page == PAGE_PLAY {
                            draw_play_volume(&mut lcd);
                        }
                    }
                    144 => {
                        // VOL+: 音量 +2 (约 +2dB)
                        adjust_volume(&mut i2c, 2);
                        footer_changed = true;
                        if page == PAGE_PLAY {
                            draw_play_volume(&mut lcd);
                        }
                    }
                    2 => {
                        // PLAY: 仅在蜂鸣器页触发短响 120ms; 其他页回到 IMU 页
                        if page == PAGE_BUZZ {
                            if trigger_beep() {
                                defmt::info!("BEEP: 120ms trigger (page 6 PLAY)");
                            }
                        } else {
                            request_page(&mut page, &mut page_changed, PAGE_IMU);
                        }
                    }
                    226 | 82 | 104 => {
                        // ALIENTEK / DELETE / 1: 回 IMU 页
                        request_page(&mut page, &mut page_changed, PAGE_IMU);
                    }
                    152 => {
                        request_page(&mut page, &mut page_changed, PAGE_SYS);
                    }
                    176 => {
                        request_page(&mut page, &mut page_changed, PAGE_NET);
                    }
                    48 => {
                        request_page(&mut page, &mut page_changed, PAGE_DIAG);
                    }
                    24 => {
                        request_page(&mut page, &mut page_changed, PAGE_IR);
                    }
                    122 => {
                        // 6: 蜂鸣器页
                        request_page(&mut page, &mut page_changed, PAGE_BUZZ);
                    }
                    16 => {
                        // 7: 汉字显示页
                        request_page(&mut page, &mut page_changed, PAGE_ZH);
                    }
                    56 => {
                        // 8: 图片显示页
                        request_page(&mut page, &mut page_changed, PAGE_IMG);
                    }
                    _ => {}
                }
            }
        }

        if page_changed {
            if (page_before == PAGE_PLAY || page_before == PAGE_REC) && page != page_before {
                let _ = audio::send(audio::AudioCmd::Stop);
            }
            if page_before == PAGE_PWM && page != PAGE_PWM {
                pwm::off();
            }
            defmt::info!("page -> {}/{}", page + 1, PAGE_COUNT);
            show_header_page(&mut lcd, page);
            draw_page(
                &mut lcd,
                page,
                &info,
                &node_cfg,
                LED_ENABLED.load(Ordering::Relaxed),
            );
            draw_footer(&mut lcd, page);
            if page == PAGE_IMG {
                img_load_needed = true;
            }
        }
        if led_changed {
            let on = LED_ENABLED.load(Ordering::Relaxed);
            defmt::info!("RGB LED -> {}", if on { "ON" } else { "OFF" });
            if page == PAGE_SYS {
                show_led_row(&mut lcd, 34 + 5 * 21, on);
            }
        }
        if !page_changed && (footer_changed || led_changed) {
            draw_footer(&mut lcd, page);
        }
        if img_load_needed && page == PAGE_IMG {
            img_load_needed = false;
            show_image_page(&mut lcd, sd_mutex, &rtc_time, page).await;
            last_activity = Instant::now();
        }

        tick = tick.wrapping_add(1);
        // 传感器/RNG 周期采样
        if aht_ok {
            if aht_wait_ticks > 0 {
                aht_wait_ticks -= 1;
                if aht_wait_ticks == 0 {
                    if let Some((t, h)) = aht.read(&mut i2c) {
                        if (-400..=850).contains(&t) && h <= 1000 {
                            AHT_TEMP_TENTHS.store(t, Ordering::Relaxed);
                            AHT_HUM_TENTHS.store(h, Ordering::Relaxed);
                            AHT_VALID.store(true, Ordering::Relaxed);
                            defmt::info!("AHT10: t={} hum={}", t, h);
                        }
                    }
                }
            } else if tick % 40 == 1 {
                if aht.trigger(&mut i2c) {
                    aht_wait_ticks = 6; // 6 * 50ms = 约 300ms 后读取
                }
            }
        }
        if ap_ok && tick % 10 == 0 {
            if let Some(d) = ap.read(&mut i2c) {
                AP_IR.store(d.ir as u32, Ordering::Relaxed);
                AP_PS.store(d.ps as u32, Ordering::Relaxed);
                AP_ALS.store(d.als as u32, Ordering::Relaxed);
                AP_VALID.store(true, Ordering::Relaxed);
                defmt::info!("AP3216C: ir={} ps={} als={}", d.ir, d.ps, d.als);
            }
        }
        if tick % 20 == 0 {
            RNG_LAST.store(rng.next_u32(), Ordering::Relaxed);
            let vref_raw = adc.blocking_read(&mut vref_ch, SampleTime::CYCLES640_5) as u32;
            let temp_raw = adc.blocking_read(&mut temp_ch, SampleTime::CYCLES640_5) as u32;
            ADC_VREF_RAW.store(vref_raw, Ordering::Relaxed);
            ADC_TEMP_RAW.store(temp_raw, Ordering::Relaxed);
            let ts_scaled = if vref_raw > 0 {
                temp_raw * vref_cal / vref_raw
            } else {
                0
            };
            let temp_tenths = if ts_cal2 > ts_cal1 {
                300 + ((ts_scaled as i32 - ts_cal1 as i32) * 800)
                    / (ts_cal2 as i32 - ts_cal1 as i32)
            } else {
                0
            };
            ADC_TEMP_TENTHS.store(temp_tenths, Ordering::Relaxed);
            let dv = if DAC_ENABLED.load(Ordering::Relaxed) {
                let dv = (DAC_LAST.load(Ordering::Relaxed) + 256) & 0xFFF;
                dac.set(Value::Bit12Right(dv as u16));
                DAC_LAST.store(dv, Ordering::Relaxed);
                dv
            } else {
                0
            };
            defmt::info!(
                "ADC: vref_raw={} temp_raw={} temp_tenths={} DAC={} TIM4_ticks={}",
                vref_raw,
                temp_raw,
                temp_tenths,
                dv,
                TIM4_TICKS.load(Ordering::Relaxed)
            );
            if IMU_TELEMETRY_ENABLED.load(Ordering::Relaxed) {
                if let Some(net) = net_stack.as_deref_mut() {
                    let aht_t = AHT_TEMP_TENTHS.load(Ordering::Relaxed);
                    let aht_h = AHT_HUM_TENTHS.load(Ordering::Relaxed);
                    let mut lb = LineBuf::new();
                    let _ = core::fmt::write(
                        &mut lb,
                        format_args!(
                            "$ENV,{},{},{},{},{},{},{},{}\r\n",
                            aht_t,
                            aht_h,
                            AP_ALS.load(Ordering::Relaxed),
                            AP_PS.load(Ordering::Relaxed),
                            AP_IR.load(Ordering::Relaxed),
                            temp_tenths,
                            vref_raw,
                            dv
                        ),
                    );
                    let _ = net.send(lb.as_bytes());
                    let unix = rtc_time
                        .now()
                        .ok()
                        .map(|d| datetime_to_unix(&d))
                        .unwrap_or(0);
                    let mut sb = LineBuf::new();
                    let _ = core::fmt::write(
                        &mut sb,
                        format_args!(
                            "$SYS,{},{},{},{},{},{},{},{},{},{}\r\n",
                            unix,
                            page as u32 + 1,
                            AUDIO_VOLUME.load(Ordering::Relaxed) as u32,
                            if LED_ENABLED.load(Ordering::Relaxed) {
                                1
                            } else {
                                0
                            },
                            audio::state() as u32,
                            audio::track() as u32 + 1,
                            audio::pos_frames(),
                            audio::total_frames(),
                            audio::rec_bytes(),
                            if info.sd_ok { 1 } else { 0 }
                        ),
                    );
                    let _ = net.send(sb.as_bytes());
                    let irs = ir::status();
                    let mut eb = LineBuf::new();
                    let _ = core::fmt::write(
                        &mut eb,
                        format_args!(
                            "$EXP,{},{},{},{},{},{},{},{},{},{},{},{},{}\r\n",
                            if pwm::enabled() { 1 } else { 0 },
                            if pwm::sweeping() { 1 } else { 0 },
                            pwm::ch1(),
                            pwm::ch2(),
                            dma_test::last_bytes(),
                            if dma_test::last_ok() { 1 } else { 0 },
                            dma_test::last_us(),
                            if eeprom::valid() { 1 } else { 0 },
                            dsp::last_us(),
                            dsp::peak_bin(),
                            dsp::peak_hz(),
                            if irs.seen { irs.key as u32 } else { 0 },
                            ir_tx::count()
                        ),
                    );
                    let _ = net.send(eb.as_bytes());
                }
            }
            if !boot_tlm_sent {
                if let Some(net) = net_stack.as_deref_mut() {
                    if net.is_tcp_connected() {
                        let f = BOOT_RESET_FLAGS.load(Ordering::Relaxed);
                        let mut bb = LineBuf::new();
                        let _ = core::fmt::write(
                            &mut bb,
                            format_args!(
                                "$BOOT,flags={:#04X},pin={},bor={},sft={},iwdg={},wwdg={},lpwr={}\r\n",
                                f,
                                f & 1,
                                (f >> 1) & 1,
                                (f >> 2) & 1,
                                (f >> 3) & 1,
                                (f >> 4) & 1,
                                (f >> 5) & 1
                            ),
                        );
                        if net.send(bb.as_bytes()) {
                            boot_tlm_sent = true;
                        }
                    }
                }
            }
        }

        // IMU 读取/遥测保持约 100ms 周期 (主循环 50ms, 每 2 轮一次; 翻页时立即刷新)
        if tick % 2 == 0 || page_changed {
            if let Some(d) = imu.read_all(&mut i2c) {
                if page == PAGE_IMU {
                    if IMU_SCALED.load(Ordering::Relaxed) {
                        let ax = d.accel_x as i32 * 1000 / 16384;
                        let ay = d.accel_y as i32 * 1000 / 16384;
                        let az = d.accel_z as i32 * 1000 / 16384;
                        let gx = d.gyro_x as i32 * 2000 / 32768;
                        let gy = d.gyro_y as i32 * 2000 / 32768;
                        let gz = d.gyro_z as i32 * 2000 / 32768;
                        show_value(&mut lcd, VALUE_X, 52, format_args!("{:>7} mg", ax));
                        show_value(&mut lcd, VALUE_X, 74, format_args!("{:>7} mg", ay));
                        show_value(&mut lcd, VALUE_X, 96, format_args!("{:>7} mg", az));
                        show_value(&mut lcd, VALUE_X, 118, format_args!("{:>6} dps", gx));
                        show_value(&mut lcd, VALUE_X, 140, format_args!("{:>6} dps", gy));
                        show_value(&mut lcd, VALUE_X, 162, format_args!("{:>6} dps", gz));
                    } else {
                        show_value(&mut lcd, VALUE_X, 52, format_args!("{:>7}", d.accel_x));
                        show_value(&mut lcd, VALUE_X, 74, format_args!("{:>7}", d.accel_y));
                        show_value(&mut lcd, VALUE_X, 96, format_args!("{:>7}", d.accel_z));
                        show_value(&mut lcd, VALUE_X, 118, format_args!("{:>7}", d.gyro_x));
                        show_value(&mut lcd, VALUE_X, 140, format_args!("{:>7}", d.gyro_y));
                        show_value(&mut lcd, VALUE_X, 162, format_args!("{:>7}", d.gyro_z));
                    }

                    let t = d.temp_tenths_c();
                    let (sign, at) = if t < 0 { ("-", -t) } else { (" ", t) };
                    show_value(
                        &mut lcd,
                        VALUE_X,
                        184,
                        format_args!("{}{}.{} C", sign, at / 10, at % 10),
                    );
                }

                let t = d.temp_tenths_c();
                if IMU_TELEMETRY_ENABLED.load(Ordering::Relaxed) {
                    // 串口遥测帧: $IMU,ax,ay,az,gx,gy,gz,temp(0.1C)\r\n
                    let mut line = LineBuf::new();
                    let _ = core::fmt::write(
                        &mut line,
                        format_args!(
                            "$IMU,{},{},{},{},{},{},{}\r\n",
                            d.accel_x, d.accel_y, d.accel_z, d.gyro_x, d.gyro_y, d.gyro_z, t
                        ),
                    );
                    if let Some(net) = net_stack.as_deref_mut() {
                        let _ = net.send(line.as_bytes());
                    }
                }

                defmt::info!(
                    "imu ax={} ay={} az={} t={} gx={} gy={} gz={}",
                    d.accel_x,
                    d.accel_y,
                    d.accel_z,
                    t,
                    d.gyro_x,
                    d.gyro_y,
                    d.gyro_z
                );
            }
        }
        if let Some(net) = net_stack.as_deref_mut() {
            net.poll();
            if let Some((epoch, src)) = net.take_time_sync() {
                TIME_SYNC_SRC.store(src, Ordering::Relaxed);
                let src_name = match src {
                    net::TIME_SRC_NTP => "NTP",
                    net::TIME_SRC_TCP => "TCP",
                    _ => "NET",
                };
                let cur_sec = rtc_time.now().ok().map(|dt| datetime_to_unix(&dt));
                let need_set = cur_sec.map_or(true, |c| (c - epoch).abs() >= 2);
                if need_set {
                    if let Some(utc_dt) = unix_to_datetime(epoch) {
                        match rtc.set_datetime(utc_dt) {
                            Ok(()) => {
                                let tz = TZ_OFFSET_HOURS.load(Ordering::Relaxed);
                                if let Some(local) = unix_to_datetime(epoch + tz as i64 * 3600) {
                                    let tz_sign = if tz >= 0 { "+" } else { "-" };
                                    let tz_abs = if tz >= 0 { tz } else { -tz };
                                    defmt::info!(
                                        "RTC synced by {}: UTC {} -> local {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC{}{}",
                                        src_name,
                                        epoch,
                                        local.year(),
                                        local.month(),
                                        local.day(),
                                        local.hour(),
                                        local.minute(),
                                        local.second(),
                                        tz_sign,
                                        tz_abs
                                    );
                                }
                                last_rtc_sec = 0xFF;
                                show_header_time(&mut lcd, &rtc_time);
                            }
                            Err(_) => defmt::warn!("RTC sync: set_datetime failed"),
                        }
                    }
                }
            }
            NET_NTP_STATE.store(net.ntp_state(), Ordering::Relaxed);
            NET_NTP_SOURCE.store(net.ntp_source(), Ordering::Relaxed);
            if let Some((is_v6, addr)) = net.ntp_server_info() {
                NET_NTP_IS_V6.store(is_v6, Ordering::Relaxed);
                for i in 0..16 {
                    NET_NTP_ADDR[i].store(addr[i], Ordering::Relaxed);
                }
                NET_NTP_VALID.store(true, Ordering::Relaxed);
            } else {
                NET_NTP_VALID.store(false, Ordering::Relaxed);
            }
            let connected = net.is_tcp_connected();
            let st = WIFI_STATE.load(Ordering::Relaxed);
            if connected && st != WIFI_ST_TCP {
                WIFI_STATE.store(WIFI_ST_TCP, Ordering::Relaxed);
            } else if !connected && st == WIFI_ST_TCP {
                WIFI_STATE.store(WIFI_ST_JOINED, Ordering::Relaxed);
            }
            let ip = net.local_ip();
            if ip != [0; 4] {
                for i in 0..4 {
                    NET_LOCAL_IP[i].store(ip[i], Ordering::Relaxed);
                }
                NET_IP_VALID.store(true, Ordering::Relaxed);
            }
            if let Some(v6) = net.local_ipv6() {
                for i in 0..16 {
                    NET_LOCAL_V6[i].store(v6[i], Ordering::Relaxed);
                }
                NET_LOCAL_V6_VALID.store(true, Ordering::Relaxed);
            }
            if let Some(t4) = net.target_ipv4() {
                for i in 0..4 {
                    NET_TARGET_ADDR[i].store(t4[i], Ordering::Relaxed);
                }
                NET_TARGET_IS_V6.store(false, Ordering::Relaxed);
                NET_TARGET_VALID.store(true, Ordering::Relaxed);
            } else if let Some(t6) = net.target_ipv6() {
                for i in 0..16 {
                    NET_TARGET_ADDR[i].store(t6[i], Ordering::Relaxed);
                }
                NET_TARGET_IS_V6.store(true, Ordering::Relaxed);
                NET_TARGET_VALID.store(true, Ordering::Relaxed);
            }
            NET_TX_COUNT.store(net.tx_frames, Ordering::Relaxed);
        }
        // 翻页时 draw_page 已经绘制过动态内容; 其余约每 2 轮 (100ms) 刷新一次
        if !page_changed && tick % 2 == 0 {
            if page == PAGE_NET {
                update_net_dynamic(&mut lcd, &node_cfg);
            } else if page == PAGE_DIAG {
                update_diag_dynamic(&mut lcd);
            } else if page == PAGE_IR {
                if !IR_HOLD.load(Ordering::Relaxed) {
                    update_ir_dynamic(&mut lcd);
                }
            } else if page == PAGE_PLAY {
                draw_play_dynamic(&mut lcd);
            } else if page == PAGE_REC {
                draw_rec_dynamic(&mut lcd);
            } else if page == PAGE_PWM {
                update_pwm_dynamic(&mut lcd);
            } else if page == PAGE_DMA {
                update_dma_dynamic(&mut lcd);
            } else if page == PAGE_IRTX {
                update_irtx_dynamic(&mut lcd);
            } else if page == PAGE_EEPROM {
                update_eeprom_dynamic(&mut lcd);
            } else if page == PAGE_DSP {
                update_dsp_dynamic(&mut lcd);
            }
        }

        // TF 卡热插拔检测: 本板卡座没有 CD 引脚，靠 SPI 轮询 (约每 500ms)
        // USB MSC 活跃期间暂停轮询, 避免降速切 400kHz/抢 SD 锁拖慢 U 盘传输
        loops = loops.wrapping_add(1);
        if loops % 10 == 0 && !usb_msc::USB_ACTIVE.load(Ordering::Relaxed) {
            let mut removed = false;
            let mut inserted = false;
            {
                let mut sd = sd_mutex.lock().await;
                if sd.initialized() {
                    if sd.is_card_present() {
                        sd_miss = 0;
                    } else {
                        sd_miss = sd_miss.saturating_add(1);
                        if sd_miss >= 2 {
                            sd_miss = 0;
                            sd.invalidate();
                            removed = true;
                        }
                    }
                } else if loops % 20 == 0 && sd.init() {
                    inserted = true;
                    defmt::info!("TF card inserted");
                    handle_sd_mounted(&mut sd, &mut flash, &mut info, &mut node_cfg);
                }
            }
            if removed {
                info.sd_ok = false;
                info.sd_type = 0;
                info.sd_sectors = 0;
                info.cfg_ok = false;
                info.fw_status = FW_UNKNOWN;
                node_cfg = NodeConfig::new();
                TZ_OFFSET_HOURS.store(node_cfg.tz_offset_hours as i32, Ordering::Relaxed);
                defmt::warn!("TF card removed");
                let ast = audio::state();
                if ast == audio::STATE_PLAYING || ast == audio::STATE_PAUSED {
                    let _ = audio::send(audio::AudioCmd::Stop);
                } else if ast == audio::STATE_RECORDING {
                    let _ = audio::send(audio::AudioCmd::StopRecord);
                }
                refresh_sd_ui(
                    &mut lcd,
                    page,
                    &info,
                    &node_cfg,
                    LED_ENABLED.load(Ordering::Relaxed),
                );
                if page == PAGE_ZH {
                    draw_zh_page(&mut lcd);
                }
                if page == PAGE_IMG {
                    img_load_needed = true;
                }
            }
            if inserted {
                TZ_OFFSET_HOURS.store(node_cfg.tz_offset_hours as i32, Ordering::Relaxed);
                refresh_sd_ui(
                    &mut lcd,
                    page,
                    &info,
                    &node_cfg,
                    LED_ENABLED.load(Ordering::Relaxed),
                );
                if page == PAGE_ZH {
                    draw_zh_page(&mut lcd);
                }
                if page == PAGE_IMG {
                    img_load_needed = true;
                }
                show_header_time(&mut lcd, &rtc_time);
            }
        }

        // 无操作超时进入待机 (Stop2): USB MSC 连接期间保持运行
        let usb_active = usb_msc::USB_ACTIVE.load(Ordering::Relaxed);
        let ast = audio::state();
        let audio_active = ast == audio::STATE_PLAYING
            || ast == audio::STATE_PAUSED
            || ast == audio::STATE_RECORDING;
        if activity || usb_active || audio_active {
            last_activity = Instant::now();
        } else if last_activity.elapsed() >= Duration::from_secs(node_cfg.standby_sec.max(5) as u64)
        {
            defmt::info!(
                "STANDBY: idle {}s, backlight off, enter Stop2 (RTC 2s slow RGB)",
                node_cfg.standby_sec
            );
            pwm::off();
            lcd.set_backlight(false);
            let reason = standby_loop(&mut red, &mut green, &mut blue);
            lcd.set_backlight(true);
            last_activity = Instant::now();
            // 唤醒后刷新界面并丢弃唤醒瞬间的按键动作
            last_rtc_sec = 0xFF;
            draw_header(&mut lcd, page, &rtc_time);
            draw_page(
                &mut lcd,
                page,
                &info,
                &node_cfg,
                LED_ENABLED.load(Ordering::Relaxed),
            );
            draw_footer(&mut lcd, page);
            if page == PAGE_IMG {
                img_load_needed = true;
            }
            wake_suppress = 2;
            let _ = KEY_EVENTS.swap(0, Ordering::Relaxed);
            defmt::info!(
                "STANDBY wake: reason=0x{:02X} (1=K0 2=K1 4=K2 8=WK_UP 10=IR_POWER)",
                reason
            );
        }

        Timer::after(Duration::from_millis(50)).await;
    }
}

/// ESP8266 网络任务: 连 WiFi -> 连桌面端 TCP -> 逐帧转发 IMU 数据
#[embassy_executor::task(pool_size = 3)]
async fn key_exti_task(mut key: ExtiInput<'static, Async>, bit: u8) {
    loop {
        key.wait_for_falling_edge().await;
        Timer::after(Duration::from_millis(30)).await;
        if key.is_low() {
            KEY_EVENTS.fetch_or(bit, Ordering::Relaxed);
        }
    }
}

#[embassy_executor::task]
async fn wwdg_task(mut wdg: WindowWatchdog<'static, embassy_stm32::peripherals::WWDG>) {
    loop {
        Timer::after(Duration::from_millis(8)).await;
        wdg.pet();
    }
}

#[embassy_executor::task]
async fn beep_task(mut beep: Output<'static>) {
    loop {
        BEEP_SIGNAL.wait().await;
        BEEP_SIGNAL.reset();
        beep.set_high();
        let ms = BEEP_DURATION_MS.load(Ordering::Relaxed).clamp(10, 5000);
        Timer::after(Duration::from_millis(ms as u64)).await;
        beep.set_low();
        BEEPING.store(false, Ordering::Release);
    }
}

#[embassy_executor::task]
async fn wkup_task(mut wk: ExtiInput<'static, Async>) {
    // WK_UP = PC13, 高电平有效; 也作为待机唤醒源
    loop {
        wk.wait_for_rising_edge().await;
        Timer::after(Duration::from_millis(30)).await;
        if wk.is_high() {
            WKUP_COUNT.fetch_add(1, Ordering::Relaxed);
        }
    }
}
