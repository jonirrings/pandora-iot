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
│       └── i2c_bitbang.rs     # GPIO 模拟 I2C
├── desktop/                   # GPUI-Kit 桌面端 (串口 + TCP 双通道显示)
├── sdcard/                    # 复制到 TF 卡根目录的文件 + 说明
└── scripts/check_sdcard.py    # TF 卡文件校验脚本
```

## 固件已实现功能

- ICM20608 六轴传感器采集，LCD 三页显示 + KEY0/1/2 操作
- USART1 (ST-Link 虚拟串口) 输出 `$IMU,...` 遥测帧
- W25Q128 QSPI Flash、SD/TF 卡 SPI、FAT32 只读加载配置与 WiFi 固件
- AP6181 (BCM43362) SDIO WiFi：固件下载、NVRAM、扫描、WPA2 STA 连接
- 网络：DHCPv4、IPv6 SLAAC、DNS A/AAAA 域名解析、TCP 客户端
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
