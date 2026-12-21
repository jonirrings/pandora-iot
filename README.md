# Pandora IoT Node (STM32L475VE + Rust/Embassy + GPUI-Kit)

正点原子潘多拉 STM32L475 IoT 开发板的 Rust 固件与桌面端上位机。

## 目录结构

```
.
├── .cargo/config.toml         # thumbv7em 目标/probe-rs runner + fw/fw-run aliases
├── Cargo.toml                 # workspace: firmware + desktop（默认构建 desktop）
├── Cargo.lock
├── rust-toolchain.toml        # stable + thumbv7em-none-eabihf
├── EXPERIMENTS.md             # 官方例程计划、进度与后续路线
├── bootloader/                # 串口 IAP Bootloader (Flash 64KB @0x08000000)
├── firmware/                  # STM32L475VE 应用固件 (no_std + Embassy, @0x08010000)
│   ├── .cargo/config.toml     # 在 firmware/ 下默认交叉编译目标
│   ├── memory.x               # 链接脚本片段: Flash 0x08010000 / 446KB、RAM、RAM2 .ram2 段
│   ├── Cargo.toml
│   ├── build.rs               # 编译 C shim + 链接 WICED AP6181 静态库
│   ├── memory.x               # 512K Flash / 96K RAM / 32K RAM2
│   ├── csrc/wiced_shims.c     # WICED 变参日志/printf shim
│   ├── vendor/                # libwifi_6181 闭源 WICED 库
│   └── src/
│       ├── main.rs            # 启动流程、主循环、按键、遥测、热插拔
│       ├── state.rs           # 全局原子状态、页面常量、SysInfo、LineBuf
│       ├── ram2.rs            # RAM2 .ram2 NOLOAD 段启动清零
│       ├── power.rs           # 待机/STOP2 时钟恢复、TIM4/RGB/EXTI 中断
│       ├── ui.rs              # LCD 页面绘制、页眉页脚、时间换算
│       ├── storage.rs         # TF 挂载后配置/字库/WiFi 固件与 Flash 写入
│       ├── shell.rs           # USMART 命令行解析执行 + FAT32 文件命令
│       ├── usb_app.rs         # USB 复合设备 MSC + CDC ACM 初始化/任务
│       ├── usb_cdc.rs         # USB CDC ACM 命令通道环形缓冲
│       ├── pwm.rs             # 实验9 TIM5 PWM 电机输出 (PA0/PA1)
│       ├── dma_test.rs        # 实验17 USART1 TX DMA1_CH4 测试
│       ├── ir_tx.rs           # 实验22 PB0 38kHz NEC 红外发射
│       ├── eeprom.rs          # 实验24 内部 Flash 模拟 EEPROM (保留末尾页)
│       ├── dsp.rs             # 实验33 128 点 FFT + FIR 滤波
│       ├── wiced.rs           # AP6181 WICED 集成层 (SDIO/RT-Thread/lwIP shim)
│       ├── net.rs             # smoltcp: DHCPv4 + SLAAC(IPv6) + DNS + TCP
│       ├── config.rs          # pandora.cfg 解析 (域名/IPv4/IPv6)
│       ├── fat32.rs           # FAT32 读写驱动 (配置/WiFi/字库/图片/WAV 录音 + 删除/统计)
│       ├── sd_card.rs         # TF 卡 SPI 驱动 (CMD18/25 多块读写) + 热插拔检测
│       ├── usb_msc.rs         # USB OTG FS MSC + SCSI 子集
│       ├── console.rs         # USART1 RX 中断环形缓冲
│       ├── w25q128.rs         # W25Q128 QSPI Flash
│       ├── lcd.rs / font.rs   # ST7789 240x240 + 8x16 ASCII 字库 + UTF-8 混排
│       ├── font_zh.rs         # Unicode 16x16 中文字库查询 (W25Q128 0x200000)
│       ├── picture.rs / jpeg.rs # BMP 流式显示 + 轻量级基线 JPEG 解码显示
│       ├── icm20608.rs        # 六轴传感器 (bit-bang I2C)
│       ├── aht10.rs           # 温湿度传感器 (I2C 0x38, SCL=PD6/SDA=PC1)
│       ├── ir.rs              # NEC 红外遥控接收 (PB1/TIM3_CH4 输入捕获)
│       ├── ap3216c.rs         # 光环境/接近/红外传感器 (I2C 0x1E, SCL=PC0/SDA=PC1)
│       └── i2c_bitbang.rs     # GPIO 模拟 I2C
├── vendor/embassy-usb-synopsys-otg/ # 本地 OTG 驱动补丁 (批量 Bulk IN / 复合设备 FIFO)
├── desktop/                   # GPUI-Kit 桌面端 (TCP 网络遥测 + 自绘标题栏)
├── sdcard/                    # 复制到 TF 卡根目录的文件 + 说明
├── scripts/check_sdcard.py    # TF 卡文件校验脚本
└── scripts/iap_flash.py       # USART1 串口 IAP 升级脚本
```

## 固件已实现功能

- ICM20608 六轴传感器采集，LCD 15 页显示 + KEY0/1/2 操作
- 遥测仅走网络：TCP 客户端输出 `$IMU` (六轴/温度)、`$ENV` (AHT10/AP3216C/ADC/DAC)、`$SYS` (时间/页面/音频/存储)、`$EXP` (PWM/DMA/EEPROM/DSP/IR TX)、`$BOOT` (复位源，连接后补发)、`$LOG` (USB MSC 状态)；UART1 (PA9 TX / PA10 RX，115200) 专用于开发调试/USMART，不输出遥测帧
- W25Q128 QSPI Flash、SD/TF 卡 SPI、FAT32 读写：加载配置/WiFi 镜像/Noto Sans CJK Unicode 字库/图片，并创建/写入 WAV 录音文件（WiFi 镜像不嵌入 MCU 固件，由 TF 卡同步到 W25Q128 0x180000；字库同步到 0x200000）
- AP6181 (BCM43362) SDIO WiFi：固件加载、NVRAM、扫描、WPA2 STA 连接；启动时仅做本地硬件初始化，扫描/连接在进入主界面后由 NET 页 KEY1 或 `wifi join` 触发，不阻塞启动
- 启动进度界面：逐行显示 LCD/ICM20608/AHT10/AP3216C/ES8388/IR RX/ADC-DAC-TIM/USART1/W25Q128/TF/扩展模块(Exp)/WiFi AP6181 的初始化状态，完成后立即进入主界面 (网络无需连接成功)
- 网络：DHCPv4（携带 Host Name option 12，路由器可显示设备名）、IPv6 SLAAC、DNS A/AAAA 域名解析、TCP 客户端 (支持域名/IPv4/IPv6 目标)
- USB OTG FS 复合设备（实验 35/36）：MSC (TF 卡 U 盘，CMD18/CMD25 多块读写 + 批量 Bulk IN) + USB CDC ACM 虚拟串口 (命令行)；PLLSAI1 提供 48MHz USB 时钟；5 个非控制端点满配，Bulk IN FIFO 调整为 384B 以适配 320-word 共享 FIFO；使用单一 5V 电源，避免 ST-Link 与 OTG 同时供电
- 系统：硬件 RNG、RTC (LSE 走时，内部 UTC，标题栏显示本地时间 + `UTC+8` 时区标记)、EXTI 按键中断、IWDG (5s) + WWDG (25ms)、TIM4 4Hz 更新中断（1Hz 计数）、ADC (VREFINT/内部温度)、DAC (PA4 阶梯输出)
- 串口 IAP：Bootloader + 应用双区，USART1 115200 帧协议 (CRC16 + CRC32) 升级应用
- 时间同步：桌面端通过 TCP 立即并每 10s 发送 `$TIME,<unix_utc>` 校准 RTC；同时支持 NTP (SNTP) 客户端：优先使用 `pandora.cfg` 的 `ntp_server`，其次 DHCP option 42，仍未提供则回退 `ntp.aliyun.com`，自动/手动对时；时区偏移可在 `pandora.cfg` 用 `tz_offset` 配置 (默认 +8)
- RGB 指示灯：启动阶段由 TIM4 4Hz 中断驱动三色轮换；初始化完成后改为每秒短闪一次 (250ms，三色轮换)；待机时每 2s 短闪 15ms
- 传感器：AHT10 温湿度、AP3216C 光照/接近/红外 (第 4 页诊断页显示)
- 待机：无操作 `standby_sec` 秒 (默认 20s，可在 `pandora.cfg` 配置) 后关闭背光并进入 STOP2，RGB 降为每 2s 短闪 15ms；按任意板载键、WK_UP 或遥控器 POWER 键唤醒
- 蜂鸣器：PB2 有源蜂鸣器默认静音，仅在第 6 页 (按 KEY0/KEY2 翻到，或遥控器数字 6) 按遥控器 PLAY 键短响 120ms，按住/连发不会长响
- 红外：NEC 遥控接收，第 5 页显示地址/键值/命令/符号/连发次数/帧数，按键可控制翻页、LED，第 6 页 PLAY 短响蜂鸣器
- 桌面端仅通过 TCP `:9000` (IPv4/IPv6 双栈) 接收网络遥测，不再打开串口接收遥测（串口/UART1 与 USB CDC 专用于外部终端命令行调试）；窗口使用 gpui-component `TitleBar` 自绘标题栏，支持 GNOME Wayland 客户端装饰下的拖动/最大化/最小化/关闭
- LCD 文本字符级脏更新：驱动缓存 8x16 ASCII / 16x16 中文字符单元 (512 项/4KB)，按 Unicode 码点缓存，未变化的字符/颜色跳过 SPI 写入
- 页面操作统一为双动作：KEY0=下一页、KEY2=上一页；每页 KEY1 + WK_UP 各绑定一个页面动作，页脚两行分别显示 `K1:` 与 `WK_UP:` 提示，内容区 y24..205，页脚 y206..239
- 汉字显示（实验 28）：UTF-8 字符串直接按 Unicode 查 PFNT 16x16 点阵（W25Q128 字库分区），缺失字模显示空心方框
- 图片显示（实验 29）：240×240 24-bit BMP 逐行流式显示；基线 JPEG (SOF0/8-bit/1 或 3 分量/4:4:4/4:2:2/4:2:0，≤32KB) 使用自研轻量解码器逐 MCU 行输出 RGB565，工作内存放在链接器管理的 RAM2 `.ram2` 段
- RAM2 规范化：`memory.x` 通过 `INSERT AFTER .uninit` 定义 `.ram2 (NOLOAD)` 段并加链接期溢出断言；JPEG 工作区与音频 chunk/PCM/录音时钟/环形缓冲改为 `#[unsafe(link_section = ".ram2")]` 静态对象，启动时 `ram2::clear_all()` 清零，ELF/map 中可直接看到各缓冲区符号与地址
- 音乐播放（实验 30）：ES8388 (I2C) + SAI1 Block A I2S (PLLSAI2 45.14MHz，44.1kHz/16-bit/立体声)，从 TF 卡流式播放 WAV PCM，支持播放/暂停、自动切下一曲；播放列表为 `AUDIO/TONE.CHORD/STEREO.WAV` + 自动发现的 `AUDIO/REC###.WAV` 录音
- 录音机（实验 31）：ES8388 差分 MIC 输入 + SAI1 Block B 同步接收 (44.1kHz/16-bit/立体声)，新增 FAT32 文件创建/簇分配/扇区写入/目录更新与 WAV 头回填，保存到 `AUDIO/REC###.WAV`，最长 120 秒；录音结束后可在第 9 页作为曲目播放
- 遥控器 VOL+/VOL-：调节 ES8388 耳机输出音量 (0..33 级，每步 2 级，-30dB..+3dB)，UP/DOWN/LEFT/RIGHT 翻页
- USMART 风格命令行（实验 11）：USART1 115200 (PA9 TX / PA10 RX，中断环形缓冲) 与 USB CDC ACM 虚拟串口共用同一命令行；输入字符实时回显到来源通道（支持退格删除、CR/LF 换行），支持 `help`/`status`/`page`/`vol`/`play`/`pause`/`stop`/`next`/`lastrec`/`rec`/`led`/`dac`/`beep`/`ntp`/`ping`/`imu`/`wifi [join|status]`，FAT32 命令 `ls [dir]`/`stat <path>`/`rm <file>`/`rmdir <dir>`/`df`，以及 `pwm on|off|sweep|ch1 <0-1000>|ch2 <0-1000>|status`、`dma [bytes]`、`ir [clear]`、`irtx [key] [repeats]`、`ee [read|write <text>|clear]`、`dsp`
- 15 页界面与双按键动作（KEY0/KEY2 保持翻页，后 5 页对应实验 9/17/22/24/33）：
  1. IMU：六轴/温度数据；KEY1 开关网络遥测 (TCP `$IMU`/`$ENV`/`$SYS`)；WK_UP 切换原始值 RAW / 物理单位 SCALED (mg, dps)
  2. SYS：外设/TF/配置/WiFi 固件/RGB/网络遥测/复位源；KEY1 开关 RGB LED；WK_UP 循环 LED 模式 AUTO/RED/GREEN/BLUE
  3. NET：网络状态 + 时间/NTP 状态；KEY1 未连接时触发 WiFi 扫描/连接，已连接后立即触发 NTP 对时；WK_UP 经 TCP 发送 `$PING`
  4. ENV：AHT10/AP3216C/ADC/DAC/TIM4/RNG；KEY1 开关 DAC 阶梯输出；WK_UP DAC 手动步进 +512
  5. IR：NEC 红外状态；KEY1 清空统计；WK_UP 冻结/继续动态刷新 (HOLD)
  6. BUZZ：蜂鸣器说明与按键测试；KEY1 短响 120ms；WK_UP 短响 500ms（按住/连续触发忽略）
  7. ZH：汉字显示实验（UTF-8/Unicode 16×16 点阵）；KEY1 切换配色/高亮样式；WK_UP 切换中文示例文本组
  8. IMG：图片显示实验 (BMP/JPEG)；KEY1 下一张；WK_UP 上一张
  9. PLAY：WAV 音乐播放（内置 TONE/CHORD/STEREO + 自动发现的 `AUDIO/REC###.WAV`）；KEY1 播放/暂停；WK_UP 下一曲
 10. REC：录音机；KEY1 开始/停止并保存 `AUDIO/REC###.WAV`（播放上次录音时按 KEY1 可停止）；WK_UP 播放最后一段录音
 11. PWM (Exp 9)：TIM5 CH1/CH2 占空比/模式/正反转状态；KEY1 开关 500..1000 自动扫描；WK_UP 手动 CH1 占空比 +100（离开页面自动停机）
 12. DMA (Exp 17)：DMA1_CH4 USART1 TX 测试状态；KEY1 发送 64B；WK_UP 发送 128B，显示字节数/耗时/PASS-FAIL
 13. IRTX (Exp 22)：PB0 38kHz NEC 发射与接收自检状态；KEY1 发送 POWER(162)；WK_UP 循环发送下一测试键
 14. EEPROM (Exp 24)：0x0807F800 保留页状态/长度/文本；KEY1 写入递增测试文本；WK_UP 回读显示
 15. DSP (Exp 33)：128 点 FFT 三峰值/FIR 结果/耗时；KEY1 运行当前预设；WK_UP 切换 3 组测试信号预设并运行
- 遥控器数字键 1..8 直接跳转对应页面；UP/DOWN/LEFT/RIGHT 在 15 页间翻页；VOL+/VOL- 调节 ES8388 音量
- 界面文字使用英文标签（第 7 页保留中文示例文本用于验证字库）；顶部页码右对齐，两位数页码 (`15/15`) 不超出屏幕
- 实验 9 PWM（TIM5 CH1/CH2 → PA0/PA1，1 kHz，正反转自动扫描/手动占空比，驱动板载电机）
- 实验 17 DMA（USART1_TX 使用 DMA1_Channel4，存储器→外设，256B 缓冲发送测试并校验 TC）
- 实验 22 红外发送（PB0 38 kHz NEC 载波，支持地址/键值/重复码；已实测自发自收 `POWER` 帧）
- 实验 24 内部 Flash EEPROM（应用末尾保留 2KB 页 `0x0807F800`，擦除/奇数对齐双字写入/CRC32/回读校验，支持跨复位保存）
- 实验 33 DSP（128 点基-2 FFT 查表旋转因子 + 8 抽头 FIR；实测主峰 bin24/1500Hz/3200、FIR dc=100/alt=0）；Cortex-M4F FPU/VFP 与 DSP 扩展指令的适用场景见 [EXPERIMENTS.md](EXPERIMENTS.md#dsp-扩展与-fpuvfp-指令适用场景)
- 例程计划与详细进度见 [EXPERIMENTS.md](EXPERIMENTS.md)

## 遥测与命令行通道

- **网络遥测 (TCP `:9000`)**：`$IMU,ax,ay,az,gx,gy,gz,temp`、`$ENV,aht_t,aht_h,als,ps,ir,temp_tenths,vref_raw,dac`、`$SYS,unix,page,vol,led,audio_state,track,pos,total,rec_bytes,sd`、`$EXP,pwm_en,pwm_sweep,ch1,ch2,dma_bytes,dma_ok,dma_us,ee_valid,dsp_us,dsp_bin,dsp_hz,ir_key,irtx_count`、`$BOOT,flags=...`、`$LOG,USB,active=0/1`；桌面端仅监听 TCP 并兼容 `$IMU` 帧，同时每 10s 下发 `$TIME` 校时。
- **UART1 (PA9/PA10, 115200)**：Bootloader IAP 与开发调试/USMART 命令行；应用不再向 UART1 输出遥测。
- **USB CDC ACM**：与 MSC 组成复合设备，枚举出命令行串口 (Linux 下通常为 `/dev/ttyACM*`)，与 UART1 共用命令集与回复。

## 构建与烧录

仓库根目录直接执行 `cargo build` 默认只构建桌面端：

```bash
cargo build                              # 桌面端 debug (line-tables-only，保留回溯行号，约 340 MB)
cargo build -p pandora-desktop
cargo build -p pandora-desktop --release # 桌面端 release (LTO + strip symbols，约 26 MB)
DISPLAY=:0 ./target/debug/pandora-desktop
# 或运行 release
DISPLAY=:0 ./target/release/pandora-desktop
```

- `[profile.dev]` 使用 `opt-level = 2` + `debug = "line-tables-only"`：相对完整 DWARF debug 大幅缩小二进制，同时保留崩溃回溯的源码行号；需要完整调试信息时可临时用 `CARGO_PROFILE_DEV_DEBUG=2 cargo build -p pandora-desktop`。
- `[profile.release]` 使用 `opt-level = 3` + LTO + `codegen-units = 1`；`[profile.release.package.pandora-desktop]` 额外 `strip = "symbols"` 以减小桌面端分发体积（约 31 MB → 26 MB）。固件与 bootloader 保留符号表，确保 probe-rs / defmt RTT 正常使用。

固件通过根目录 alias 构建/烧录（目标 `thumbv7em-none-eabihf` 与 probe-rs runner 在根 `.cargo/config.toml` 配置）：

```bash
cargo bl                            # 构建 Bootloader
cargo bl --release                  # 构建 release Bootloader
cargo fw                            # 构建应用固件
DEFMT_LOG=info cargo fw-run --release   # release 烧录应用并运行
```

### Flash 分区与 Bootloader

- `0x08000000 .. 0x0800FFFF` (64KB)：串口 IAP Bootloader
- `0x08010000 .. 0x0807F7FF` (446KB)：应用固件（末 2KB 页 `0x0807F800..0x0807FFFF` 保留给内部 Flash EEPROM 实验 24，Bootloader 最大应用限制同步为 446KB）
- 新板/整片擦除后先烧录一次 Bootloader：

```bash
cargo bl --release
probe-rs download --chip STM32L475VE --verify target/thumbv7em-none-eabihf/release/pandora-bootloader
probe-rs download --chip STM32L475VE --verify target/thumbv7em-none-eabihf/release/pandora-firmware
```

- Bootloader 启动时等待 500ms 接收 `0x55` 同步字节；无请求则直接跳转应用。应用无效时持续等待串口升级。
- 串口 IAP 升级（USART1 PA9/PA10，115200；ELF 会自动用 objcopy 提取）：

```bash
python3 scripts/iap_flash.py --port /dev/ttyUSB0 --bin target/thumbv7em-none-eabihf/release/pandora-firmware
# 或 ST-Link 虚拟串口
python3 scripts/iap_flash.py --port /dev/ttyACM0 --bin target/thumbv7em-none-eabihf/release/pandora-firmware
```

先运行脚本并保持串口打开，然后按复位/重新上电；脚本会持续发送同步字节进入 IAP，擦除、分帧写入、CRC32 校验并跳转应用。

也可以继续在 `firmware/` 目录下构建（`firmware/.cargo/config.toml` 指定默认目标）：

```bash
cd firmware
cargo build
DEFMT_LOG=info cargo run --release
```

## TF 卡配置

把 `sdcard/pandora.cfg`、`sdcard/wifi_image_1.0.rbl`、`sdcard/SYSTEM/`、`sdcard/PICTURE/` 复制到 FAT32 格式的 TF 卡根目录。
详见 `sdcard/README.txt`，可用 `python3 scripts/check_sdcard.py` 校验。
