# Pandora IoT Node (STM32L475VE + Rust/Embassy + GPUI-Kit)

正点原子潘多拉 STM32L475 IoT 开发板的 Rust 固件与桌面端上位机。

## 目录结构

```
.
├── Cargo.toml                 # workspace: firmware + desktop
├── Cargo.lock
├── rust-toolchain.toml        # stable + thumbv7em-none-eabihf
├── firmware/                  # STM32L475VE 固件 (no_std + Embassy)
│   ├── Cargo.toml
│   ├── build.rs               # 编译 C shim + 链接 WICED AP6181 静态库
│   ├── memory.x               # 512K Flash / 96K RAM / 32K RAM2
│   ├── csrc/wiced_shims.c     # WICED 变参日志/printf shim
│   ├── vendor/                # libwifi_6181 闭源 WICED 库
│   └── src/
│       ├── main.rs            # 启动流程、LCD 页面、按键、遥测、热插拔
│       ├── wiced.rs           # AP6181 WICED 集成层 (SDIO/RT-Thread/lwIP shim)
│       ├── net.rs             # smoltcp: DHCPv4 + SLAAC(IPv6) + DNS + TCP
│       ├── config.rs          # pandora.cfg 解析 (域名/IPv4/IPv6)
│       ├── fat32.rs           # FAT32 只读驱动 (TF 卡加载配置/固件)
│       ├── sd_card.rs         # TF 卡 SPI 驱动 + 热插拔检测
│       ├── w25q128.rs         # W25Q128 QSPI Flash
│       ├── lcd.rs / font.rs   # ST7789 240x240 + 8x16 ASCII 字库
│       ├── icm20608.rs        # 六轴传感器 (bit-bang I2C)
│       ├── aht10.rs           # 温湿度传感器 (I2C 0x38, SCL=PD6/SDA=PC1)
│       ├── ir.rs              # NEC 红外遥控接收 (PB1/TIM3_CH4 输入捕获)
│       ├── ap3216c.rs         # 光环境/接近/红外传感器 (I2C 0x1E, SCL=PC0/SDA=PC1)
│       └── i2c_bitbang.rs     # GPIO 模拟 I2C
├── desktop/                   # GPUI-Kit 桌面端 (串口 + TCP 双通道显示)
├── sdcard/                    # 复制到 TF 卡根目录的文件 + 说明
└── scripts/check_sdcard.py    # TF 卡文件校验脚本
```

## 固件已实现功能

- ICM20608 六轴传感器采集，LCD 6 页显示 + KEY0/1/2 操作
- USART1 (ST-Link 虚拟串口) 输出 `$IMU,...` 遥测帧
- W25Q128 QSPI Flash、SD/TF 卡 SPI、FAT32 只读加载配置与 WiFi 固件
- AP6181 (BCM43362) SDIO WiFi：固件下载、NVRAM、扫描、WPA2 STA 连接
- 网络：DHCPv4、IPv6 SLAAC、DNS A/AAAA 域名解析、TCP 客户端 (支持域名/IPv4/IPv6 目标)
- 系统：硬件 RNG、RTC (LSE 走时，内部 UTC，标题栏显示本地时间 + `UTC+8` 时区标记)、EXTI 按键中断、IWDG (5s) + WWDG (25ms)、TIM4 1Hz 中断、ADC (VREFINT/内部温度)、DAC (PA4 阶梯输出)
- 时间同步：桌面端通过 TCP 发送 `$TIME,<unix_utc>` 校准 RTC；时区偏移可在 `pandora.cfg` 用 `tz_offset` 配置 (默认 +8)
- 启动阶段 TIM4 4Hz 中断驱动 RGB 呼吸/走马灯，联网等待期间指示灯也立即工作
- 传感器：AHT10 温湿度、AP3216C 光照/接近/红外 (第 4 页诊断页显示)
- 待机：无操作 `standby_sec` 秒 (默认 20s，可在 `pandora.cfg` 配置) 后关闭背光并进入 STOP2，RGB 降为每 2s 短闪 15ms；按任意板载键、WK_UP 或遥控器 POWER 键唤醒
- 蜂鸣器：PB2 有源蜂鸣器默认静音，仅在第 6 页 (按 KEY0/KEY2 翻到，或遥控器数字 6) 按遥控器 PLAY 键短响 120ms，按住/连发不会长响
- 红外：NEC 遥控接收，第 5 页显示地址/键值/命令/符号/连发次数/帧数，按键可控制翻页、LED，第 6 页 PLAY 短响蜂鸣器
- 桌面端同时接收串口与 TCP `:9000` (IPv4/IPv6 双栈)

## 构建与烧录

固件构建需在 `firmware/` 目录下执行（`firmware/.cargo/config.toml` 指定目标与 probe-rs）：

```bash
cd firmware
DEFMT_LOG=info cargo run
```

桌面端：

```bash
cargo build -p pandora-desktop
DISPLAY=:0 ./target/debug/pandora-desktop
```

## TF 卡配置

把 `sdcard/pandora.cfg` 和 `sdcard/wifi_image_1.0.rbl` 复制到 FAT32 格式的 TF 卡根目录。
详见 `sdcard/README.txt`，可用 `python3 scripts/check_sdcard.py` 校验。
