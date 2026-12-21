# Pandora STM32L475 例程计划与进度

最后更新：2026-12-21

- 固件：`firmware/`（STM32L475VE，`no_std` + Embassy）
- 桌面端：`desktop/`（GPUI-Kit，TCP `:9000` 网络遥测 + 自绘标题栏 / 客户端装饰）
- 参考：正点原子《STM32L475 开发指南-裸机例程 V1.1》36 个 HAL 库例程

状态图例：✅ 完成　🟡 部分完成　⬜ 未开始　➖ 不适用/跳过

## 总体进度

- 官方 1–36 例程：**35 个完成，0 个部分完成，0 个未开始，1 个跳过**
- 实验 0-1 / 0-2 / 0-3 为工程模板/CubeMX 章节，Rust/Embassy 工程不适用
- 除官方例程外，已额外完成 AP6181 WiFi、IPv4/IPv6/DNS/TCP、桌面端以及 USB OTG MSC 读卡器
- 最近验证的 release 固件占用（`DEFMT_LOG=info`）：`text ≈ 379 KB`、`data ≈ 1.5 KB`、主 RAM `bss ≈ 83 KB`（链接器管理的 RAM2 `.ram2` 段 31,440 B，`size` 合计 bss≈114 KB）（应用 Flash 分区 446 KB + 2 KB EEPROM 保留页 / RAM 96 KB + RAM2 32 KB）

## 官方例程对照

| 实验 | 名称 | 状态 | 当前实现/说明 |
|---:|---|---|---|
| 0-1 | Template 工程模板-新建工程 | ➖ | Rust/Embassy 工程无需 |
| 0-2 | Template 工程模板-调试 | ➖ | 使用 probe-rs + defmt |
| 0-3 | Template 工程模板-CubeMX | ➖ | 不使用 CubeMX |
| 1 | 跑马灯 (RGB) | ✅ | PE7/PE8/PE9 共阳 RGB；启动 4Hz 轮换，初始化后 1Hz 短闪 (250ms)，待机 2s 慢闪 15ms |
| 2 | 蜂鸣器 | ✅ | PB2 有源蜂鸣器；默认静音，仅第 6 页遥控 PLAY 响 120ms |
| 3 | 按键输入 | ✅ | KEY0/KEY2 翻页，KEY1 + WK_UP 双页面动作 (EXTI 中断消抖) |
| 4 | 串口通讯 | ✅ | USART1 115200 (PA9 TX / PA10 RX) 用于调试/USMART 命令行，中断环形接收；应用遥测改走 TCP 网络，UART 不再输出遥测帧 |
| 5 | 外部中断 | ✅ | 按键 EXTI、WK_UP、红外唤醒 |
| 6 | 独立看门狗 | ✅ | IWDG 5s |
| 7 | 窗口看门狗 | ✅ | WWDG 25ms，独立任务 + 阻塞路径喂狗 |
| 8 | 定时器中断 | ✅ | TIM4 4Hz 更新中断（1Hz 计数/启动 RGB）；TIM2 作 Embassy 时间驱动 |
| 9 | PWM 输出 | ✅ | TIM5_CH1/CH2 → PA0/PA1 AF2，1 kHz (1MHz/ARR999)，驱动板载电机；`pwm on/off/sweep/ch1/ch2/status`，自动扫描 500..1000 往返并正反转；TIM2 仍作 Embassy 时间驱动 |
| 10 | TFTLCD 显示 | ✅ | ST7789 240×240，SPI3，15 页界面（支持 8×16 ASCII + 16×16 Unicode 汉字混排；第 11-15 页对应实验 9/17/22/24/33） |
| 11 | USMART 调试组件 | ✅ | USART1 115200 + USB CDC ACM 共用文本命令行 (help/status/page/vol/play/pause/stop/next/lastrec/rec/led/dac/beep/ntp/ping/imu)；输入字符回显到来源通道并支持退格编辑；新增 FAT32 命令 `ls`/`stat`/`rm`/`rmdir`/`df` (解析目录、删除文件/空目录、FSInfo 空闲簇统计)；解析执行拆分到 `shell.rs` |
| 12 | RTC 实时时钟 | ✅ | LSE 走时，内部 UTC，桌面端 TCP `$TIME` 校时 |
| 13 | 硬件随机数 | ✅ | RNG 生成 TCP 随机种子 |
| 14 | 待机唤醒 | ✅ | STOP2 实现（非硬件 Standby），RTC 2s 慢闪 RGB；KEY/WK_UP/IR POWER 唤醒 |
| 15 | ADC | ✅ | ADC1 VREFINT + 内部温度传感器 |
| 16 | DAC | ✅ | DAC1 CH1 PA4 阶梯输出 |
| 17 | DMA | ✅ | USART1_TX 使用 DMA1_Channel4 (C4S=2)，存储器→外设 8-bit，256B 静态缓冲；`dma [bytes]` 实测 64B 5552us、128B 11104us 并校验 TC；避开 DMA2_CH4 SDIO 与音频 DMA2_CH1/2 |
| 18 | 温湿度传感器 (AHT10) | ✅ | I2C 0x38，第 4 页诊断页显示 |
| 19 | 光环境传感器 (AP3216C) | ✅ | I2C 0x1E，ALS/PS/IR 第 4 页显示 |
| 20 | 六轴传感器 (ICM20608) | ✅ | bit-bang I2C，主界面 + `$IMU` 遥测 |
| 21 | 红外接收 | ✅ | PB1/TIM3_CH4 输入捕获，NEC 38kHz 解码，第 5 页状态 |
| 22 | 红外发送 | ✅ | PB0 38kHz 载波 (13us 低/13us 高) + NEC 9ms/4.5ms 引导 + 32 位数据/重复码，TIM5 1MHz 计数器微秒延时；`irtx [key] [repeats]`，实测自发自收 POWER 键帧 (nec=0x45, sym=POWER) |
| 23 | QSPI 实验 (W25Q128) | ✅ | 16 MB QSPI Flash，WiFi 镜像分区 0x180000，Unicode 字库分区 0x200000 |
| 24 | FLASH 模拟 EEPROM | ✅ | 应用分区末尾保留 2KB 页 0x0807F800；`ee read/write <text>/clear` 整页擦除 + 112B 记录 + CRC32 + 回读校验，支持跨复位保存；memory.x 应用缩至 446KB，bootloader 上限同步 |
| 25 | 内存管理 | ➖ | Rust 静态内存/无堆场景跳过 |
| 26 | SD 卡实验 | ✅ | SPI1 TF 卡驱动 + 500ms 热插拔检测（USB 活跃时暂停） |
| 27 | FATFS 实验 | ✅ | FAT32 读写：读取配置/RBL/字库/图片/音频与子目录查找；新建 8.3 文件、分配/链接簇、双 FAT 更新、目录项写入与 WAV 头回填 (录音 REC###.WAV)；命令行支持列目录/stat/删除文件/删除空目录/FSInfo df，PC 可经 USB MSC 读写 |
| 28 | 汉字显示 | ✅ | UTF-8/Unicode 16×16 点阵字库 `SYSTEM/FONT/FONT16_U.BIN`（21,791 字，PFNT 平坦索引），TF 同步到 W25Q128 0x200000；第 7 页汉字/中英混排显示，KEY1 切换样式 |
| 29 | 图片显示 | ✅ | 第 8 页从 TF/FAT32 显示 240×240 24-bit BMP（流式）与基线 JPEG (SOF0/4:4:4/4:2:2/4:2:0，≤32KB，自研解码器，复用 SRAM2)，KEY1 切换图片；实测 BMP≈320ms、JPEG≈475ms |
| 30 | 音乐播放 | ✅ | 第 9 页：ES8388 I2C + SAI1 Block A I2S (PLLSAI2 45.142857MHz，44.1kHz/16-bit/立体声)，流式播放 WAV PCM；KEY1 播放/暂停，WK_UP 下一曲，自动循环 TONE/CHORD/STEREO 及自动发现的 AUDIO/REC###.WAV；遥控器 VOL+/VOL- 调 ES8388 音量 |
| 31 | 录音机 | ✅ | 第 10 页：板载差分 MIC -> ES8388 ADC -> SAI1 Block B 同步接收 (Master A 发 0 时钟)，16-bit 44.1kHz 立体声，FAT32 写入 AUDIO/REC###.WAV (最长 120s)，WAV 头回填；KEY1 录音/停止保存，WK_UP 播放最后录音；实测录音 0 overrun、文件头/大小/波形校验通过；第 11-15 页为 PWM/DMA/IRTX/EEPROM/DSP 实验页面 |
| 32 | FPU 实验 | ✅ | `thumbv7em-none-eabihf` 已启用硬件 FPU（无单独演示） |
| 33 | DSP 实验 | ✅ | `dsp` 运行 128 点 radix-2 FFT（查表旋转因子，f32，实测 272us；峰值 bin24/1500Hz/3200、bin12/750Hz/1920、bin3/188Hz/640）与 8 抽头 FIR (dc=100, alt=0, ok=1) |
| 34 | 串口 IAP | ✅ | Bootloader @0x08000000 (64KB) + 应用 @0x08010000 (448KB)；USART1 115200 帧协议 (CRC16/CRC32)，`scripts/iap_flash.py` 升级；已实测串口升级并跳转 |
| 35 | USB 读卡器 (Slave) | ✅ | USB OTG FS MSC 暴露 TF 卡；CMD18/CMD25 + 批量 Bulk IN 256B；release 实测约读 690 KB/s、写 360 KB/s、挂载约 4s |
| 36 | USB 虚拟串口 (Slave) | ✅ | USB OTG FS 复合设备：MSC (TF 卡) + CDC ACM 命令行串口；IAD 复合描述符，5 个非控制端点；Bulk IN FIFO 384B 适配 320-word 共享 FIFO；CDC 与 UART1 共用 USMART 命令行；已接 OTG 主机实测枚举为 0483:5720 (Pandora TF MSC + CDC)，/dev/ttyACM0 命令行 help/status/ls/stat/df 收发正常 |

## 已完成的扩展功能

- AP6181 (BCM43362) SDIO WiFi：WICED 固件加载、扫描、WPA2 STA 连接；启动阶段仅本地初始化 (PD1/SDIO/固件)，主界面立即进入，联网由 NET 页 KEY1 或 `wifi join` 按需触发
- 启动进度界面：逐行显示 LCD/ICM20608/AHT10/AP3216C/ES8388/IR RX/ADC-DAC-TIM4/USART1/W25Q128/TF/Exp/WiFi 的初始化状态，完成后直接进入主界面 (网络不必连接成功)
- 网络：DHCPv4、IPv6 SLAAC、DNS A/AAAA、TCP 客户端（域名/IPv4/IPv6 目标）
- 桌面端：GPUI-Kit 仅 TCP `:9000` 网络遥测显示 + 自绘标题栏；连接后立即并每 10s 下发 `$TIME`
- 配置：`pandora.cfg` 支持 `wifi_ssid` / `wifi_pass` / `server_host` / `server_port` / `dns_server` / `standby_sec` / `tz_offset` / `hostname` / `ntp_server`
- DHCPv4 请求携带 Host Name option 12（默认 `pandora`，可在 `pandora.cfg` 配置），并请求 option 42 NTP 服务器
- 时间同步：支持桌面端 TCP `$TIME` 与 NTP (SNTP) 客户端；NTP 服务器优先取 `ntp_server`，其次 DHCP option 42，未提供时回退 `ntp.aliyun.com`；自动/手动（NET 页 KEY1）对时
- 15 页界面与 KEY1/WK_UP 双动作：IMU(遥测 / RAW-SCALED)、SYS(LED 开关 / LED 模式)、NET(WiFi 连接-NTP 对时 / TCP PING)、ENV(DAC 开关 / DAC 步进)、IR(清空 / HOLD)、BUZZ(120ms / 500ms)、ZH(配色 / 示例文本)、IMG(下一张 / 上一张)、PLAY(播放暂停 / 下一曲)、REC(录音停止保存 / 播放最后录音)、PWM(自动扫描开关 / 手动占空比 +100)、DMA(64B / 128B USART1 DMA 发送)、IRTX(POWER / 下一测试键)、EEPROM(写入测试文本 / 回读)、DSP(运行 / 切换预设)；页脚分两行显示 K1 与 WK_UP 动作，离开 PWM 页面自动停机
- 中文显示：UTF-8 字符串直接解析 Unicode 码点，16×16 点阵从 W25Q128 0x200000 查询；字库来源 Noto Sans CJK SC，覆盖 GBK/CP936 可解码的 21,791 个 BMP 字符，生成脚本 `scripts/gen_unicode_font.py`
- 图片显示：BMP 24-bit 流式显示；基线 JPEG 自研解码器（Huffman + 反量化 + f32 IDCT + 最近邻色度上采样），逐 MCU 行 RGB565 输出，解码工作区通过 `.ram2` 段放在 RAM2，主机端与 PIL 解码平均误差约 2–4/255
- 音频播放/录音：PLLSAI2 (4MHz*79/7=45.142857MHz) + SAI1 A 异步主发/B 内部同步；ES8388 差分 MIC、I2S 16-bit；DMA 环形缓冲、PCM 转换缓冲、录音时钟 TX 缓冲与 WAV chunk 缓冲均为 `.ram2` 段静态对象，由链接器统一分配在 RAM2；FAT32 录音写入支持单段最长 120s；录音文件自动加入第 9 页播放列表；遥控器 VOL+/VOL- 调节 ES8388 输出音量
- 界面：新增页面使用英文标签；顶部页码右对齐适配两位数；页脚两行 (`K1` / `WK_UP`)；内容区 y24..205
- USMART 命令行：USART1 中断接收环形缓冲 (256B) + USB CDC ACM 通道缓冲；命令在 `shell.rs` 解析执行，可控制页面/音量/播放/录音/LED/DAC/蜂鸣器/NTP/TCP PING/IMU 显示、WiFi 按需连接 `wifi join/status` 及 FAT32 `ls/stat/rm/rmdir/df`；输入字节实时回显到来源通道（UART1 或 CDC），支持退格 `0x08/0x7F` 擦除与 CR/LF 换行；USART1 RX=PA10 上拉
- 遥测网络化：`$IMU`/`$ENV`/`$SYS`/`$BOOT`/`$LOG` 仅经 TCP 发送；UART1 仅保留调试/USMART 交互，USB CDC ACM 提供命令行串口
- 代码结构：`main.rs` 拆分出 `state.rs` / `power.rs` / `ui.rs` / `storage.rs` / `shell.rs` / `usb_app.rs` / `usb_cdc.rs`，`main.rs` 由约 3800 行降至约 1450 行
- 依赖更新：桌面端 `gpui-kit` 1.0.0 → 1.1.0 (及同源 gpui-base/component/fast 1.1.0/0.1.24、tokio 1.55 等锁文件更新) 构建通过；固件 `embassy-stm32 0.6.0` 为最新版，`embassy-usb 0.7.0`/`embassy-sync 0.9.0` 与当前 embassy-stm32 0.6 依赖体系不兼容，暂不跨大版本升级
- WiFi 镜像：不嵌入 MCU 固件；TF 卡 `wifi_image_1.0.rbl` 自动比较/写入 W25Q128 `0x180000`
- 掉电/复位诊断：TCP 网络遥测在连接后补发 `$BOOT,flags=...` 复位源标志 (UART 不再输出)
- 桌面端：移除串口遥测线程与 `serialport` 依赖，仅接收 TCP 网络遥测；窗口使用 gpui-component `TitleBar` 自绘标题栏并显式客户端装饰，解决 GNOME Wayland 下缺少标题栏/最小化/最大化/关闭按钮的问题
- 构建：根目录 `cargo build` 默认构建桌面端；`cargo fw` / `cargo fw-run` 构建/烧录固件；release 开启 LTO

## 后续计划

### 后续可选扩展

1. 桌面端命令行输入框/终端（通过 USB CDC ACM 或 TCP），以及 TF 录音文件批量管理（固件已具备 `ls/stat/rm/rmdir/df`）
2. 将 DSP 连接到实时 IMU 采样流做振动频谱显示，或增加 PWM 独立调光页面
3. 保持单一 5V 供电条件下定期复测 USB MSC + CDC 复合设备、WiFi 与低功耗待机


## DSP 扩展与 FPU/VFP 指令适用场景

Cortex-M4F 提供两套不同指令，不要混淆：

- **FPU/VFP**：硬件单精度浮点指令，如 `vadd.f32`、`vsub.f32`、`vmul.f32`、`vmla.f32`、`vdiv.f32`、`vsqrt.f32`、`vcvt.*.f32`。
- **DSP 扩展**：整数 SIMD/MAC/饱和运算，如 `smlad`、`smuad`、`smlal`、`sadd16`、`ssub16`、`ssat`、`usat`、`pkhbt` 等，适合 Q7/Q15/Q31 定点数据。
- Cortex-M4F 没有 NEON，FPU 只支持单精度 `f32`；`f64` 走软件浮点，性能明显下降。

| 场景 | 更适合 |
|---|---|
| IMU 姿态解算、Madgwick、Kalman、传感器融合 | **FPU/VFP** |
| 浮点 PID/控制算法、复杂系数、三角函数/平方根 | **FPU/VFP** |
| JPEG IDCT、RGB 归一化、图像算法原型 | **FPU/VFP** |
| 音频/振动 FFT、f32 FIR/IIR、频谱分析 | **FPU/VFP**（实现简单、动态范围大） |
| 麦克风/ADC 16-bit 定点音频、Q15 FIR/IIR/均衡/音量/重采样 | **DSP 扩展** |
| 电机 FOC/Clark-Park、定点 PID/滤波 | **DSP 扩展** |
| 8-bit/16-bit 图像阈值、颜色转换、均值/卷积滤波 | **DSP 扩展** |
| 高频中断内的短小实时处理 | **DSP 扩展**更稳妥（无 FPU 上下文保存开销） |
| SPI/SD/LCD/WiFi/USB/Flash 读写、协议解析、状态机 | 两者收益都不明显，瓶颈在 I/O/DMA/存储带宽 |

注意点：

- **FPU/VFP**：直接写 Rust `f32` 即可，编译器按 `thumbv7em-none-eabihf` 自动生成 VFP 指令；但 `vdiv.f32`/`vsqrt.f32` 延迟较高，且不要在中断/异常里使用浮点，否则会触发 lazy stacking 增加中断延迟。当前固件的 TIM4、IR RX、EXTI、DMA 等 ISR 保持纯整数，主循环/任务里的 DSP/JPEG 使用 FPU。
- **DSP 扩展**：Q15 数据内存更小、双 16-bit MAC 吞吐高、饱和运算方便，且不引入 FPU 上下文开销；但需要手动设计 Q 格式、缩放、舍入和防溢出，代码可读性/移植性不如浮点。
- **原版实验 33**：调用 CMSIS-DSP 的 `arm_sin_f32`/`arm_cos_f32`/`arm_cfft_radix4_f32`/`arm_cmplx_mag_f32`，实际执行路径是 FPU/VFP（含 `vsqrt.f32`），没有使用 DSP 扩展整数 SIMD 指令；库中的 q7/q15/q31 定点函数才会使用 DSP 扩展。
- **本固件实验 33**：`dsp.rs` 是普通 Rust `f32` 源码，编译器自动生成 `vadd/vmul/vmla/vdiv.f32` 等标量 VFP 指令；没有显式内联汇编、CMSIS-DSP 或 DSP 扩展 intrinsics。若需要显式演示 DSP 扩展，可增加 Q15/Q31 的 FIR/点积/FFT 对比实现。
- 对 I/O 受限的前面实验（PWM、DMA、IR 收发、EEPROM、RTC、LCD 文本、USB/WiFi/Flash 等），FPU/DSP 指令不会带来明显性能提升；应优先用 DMA、缓存、链接脚本/内存布局和算法优化。

## 开发与硬件注意事项

- 定时器/外设占用：
  - SAI1 Block A/B + DMA2_CH1/CH2：ES8388 音频播放/录音（PE2..PE6 AF13）；PLLSAI2 提供 45.142857MHz 时钟
  - TIM2：Embassy 时间驱动
  - TIM3_CH4：红外接收输入捕获
  - TIM4：4Hz 更新中断（1Hz 计数、启动 RGB）
  - TIM5：1MHz PWM 输出 (CH1/CH2 → PA0/PA1 电机，实验9) + 红外发射微秒延时基准 (实验22)
  - TIM7：USB 中断执行器使用的向量
  - DMA1_Channel4：USART1_TX DMA 测试 (实验17)
  - SDMMC1 + DMA2_CH4：AP6181 SDIO
  - SPI1：TF 卡；SPI3：LCD；QSPI：W25Q128；I2C 为 GPIO 模拟
- USB 供电：ST-Link 与 USB_OTG 的 VBUS 直接并到同一电源网络，无二极管隔离；测试 OTG 时使用单一 5V 电源，避免双电源同时插入；USB TTL 只接 TX/RX/GND
- Flash 分区：Bootloader @0x08000000 64KB，应用 @0x08010000 446KB（当前约 379KB），末尾 2KB 页 `0x0807F800` 保留给实验 24 内部 Flash EEPROM（Bootloader APP_MAX_SIZE=446KB）；串口 IAP 与 USMART 命令行共用 USART1 PA9/PA10 115200；USB CDC ACM 另提供命令行串口
- Flash/RAM 余量：不要把 WiFi RBL/字库/图片嵌入固件；继续保持 TF 卡/W25Q128 外部存放；应用占用约 379 KB/446 KB，主 SRAM 剩余约 11 KiB（含栈），32 KiB RAM2 由链接脚本 `.ram2 (NOLOAD)` 段统一管理（当前静止对象合计 31,440 B：JPEG 工作区 + 音频 chunk/PCM/录音时钟/共享环形缓冲，剩余约 1.3 KB；链接器溢出会直接报错）
- W25Q128 分区：WiFi RBL `0x180000` 起约 1 MB；Unicode 字库 `0x200000` 起 1 MB（当前字库 828,416 字节，结束于 `0x2CA400`）
- LCD 文本缓存：512 项直接映射字符缓存（4 KiB，8 字节/项）实现 ASCII/16×16 汉字脏字符跳过；`fill_rect` 与图片整行写入会自动失效相交字符缓存
- 构建与烧录命令见根目录 [README.md](README.md)
