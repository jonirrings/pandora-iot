Pandora IoT 节点 TF 卡文件说明
================================

重要: TF 卡必须是 FAT32 文件系统 (MBR 分区, 512 字节扇区)。
      固件支持读取 FAT32 + VFAT 长文件名; 不支持 NTFS / exFAT。

Linux 下格式化为 FAT32 (会清空卡上所有数据):
    sudo umount /dev/sdX1
    sudo mkfs.vfat -F 32 -n PANDORA /dev/sdX1

复制到 TF 卡根目录:
1. wifi_image_1.0.rbl  — AP6181 (BCM43362) WiFi 固件镜像 (212608 字节)
2. pandora.cfg         — 节点配置
3. SYSTEM/FONT/FONT16_U.BIN — UTF-8/Unicode 16x16 中文点阵字库 (828,416 字节)
                                 格式见 SYSTEM/FONT/README.txt
4. PICTURE/*.BMP / *.JPG    — 240x240 图片显示实验资源
                                 含 COLOR_BARS.BMP / PANDORA.BMP / PANDORA.JPG
                                 支持 24-bit BMP 与基线 JPEG (SOF0, ≤32KB)
5. AUDIO/*.WAV              — 音频实验资源 (16-bit PCM 44.1kHz 立体声)
                                 含内置测试 TONE.WAV / CHORD.WAV / STEREO.WAV
                                 录音机会新增 REC###.WAV 并自动加入播放列表
                                 说明见 AUDIO/README.txt

pandora.cfg 字段:
- wifi_ssid / wifi_pass         WiFi 名称和密码 (2.4GHz, WPA2)
- server_host                   上报目标: 可以是域名、IPv4、IPv6 字面量
                                (旧字段 server_ip 仍兼容)
- server_port                   TCP 端口，如 9000
- dns_server (可选)             手动指定 DNS 服务器 IP；不填则使用 DHCP 下发的 DNS
- standby_sec (可选)            无操作自动进入待机的秒数，5..3600，默认 20
- tz_offset (可选)             显示时区偏移小时，-12..14，默认 8 (UTC+8，也可写 UTC+8)
- hostname (可选)              DHCP Host Name (option 12)，路由器侧显示的主机名，
                                默认 pandora，最多 63 字符，仅支持字母/数字/-/_/.
- ntp_server (可选)            NTP 服务器 (IP 或域名)；留空则优先使用 DHCP option 42
                                下发的 NTP 服务器，未下发时回退 ntp.aliyun.com

网络行为:
- IPv4: DHCPv4 自动获取地址/网关/DNS；DHCP Discover/Request 携带 Host Name (option 12)
- IPv6: SLAAC (接收 Router Advertisement) 自动获取全局地址和默认路由
- 域名目标: 优先查询 AAAA 并尝试 IPv6 TCP；无 AAAA 时自动回退 A (IPv4)
- 目标为 IPv4/IPv6 字面量时跳过 DNS
- 屏幕第 3 页 (NET) 显示 WiFi 状态/SSID/IPv4/IPv6/Host:Port/Target/MAC/TX 以及
  Time 同步来源和当前 NTP 服务器；KEY1 立即触发一次 NTP 对时

USB OTG U 盘模式:
- 将 Micro USB 线插到板载 USB_OTG 口 (PA11/PA12)，电脑会出现 "TF Card MSC" U 盘
- 电脑可直接读写/格式化 TF 卡 (固件只提供底层扇区读写，不直接写 FAT)
- 在电脑上安全弹出后再拔卡；TF 卡作为 USB 设备共享，连接期间自动待机不会进入

时间与同步:
- RTC 使用板载 LSE 32.768kHz 晶振走时，内部保存 UTC，跨复位/待机保持
- 标题栏显示本地时间 + 时区标记 (如 UTC+8)；时区由 pandora.cfg 的 tz_offset 决定，默认 +8
- 桌面端 pandora-desktop 连上 TCP 后会立即并每 10s 发送 $TIME,<unix_utc> 校准 RTC
- 固件内置 NTP (SNTP) 客户端：优先使用 pandora.cfg 的 ntp_server，未配置时使用
  DHCP option 42 下发的 NTP 服务器，仍未提供时回退到 ntp.aliyun.com；
  联网后自动同步并约每小时刷新一次，NET 页按 KEY1 可立即对时

RGB 指示与待机:
- 启动阶段 RGB 4Hz 三色轮换；初始化完成后每秒短闪一次 (亮 250ms，三色轮换)
- 无操作 standby_sec 秒后关闭屏幕背光并进入 STOP2 低功耗待机，RGB 改为每 2s 短闪 15ms
- 任意 KEY0/KEY1/KEY2、WK_UP 或遥控器 POWER 键唤醒并恢复背光
- 蜂鸣器默认不响；第 6 页按 KEY1 / 遥控器 PLAY 短响 120ms，按 WK_UP 短响 500ms

页面与双按键动作 (KEY0=下一页, KEY2=上一页，保持不变):
- 第 1 页 IMU : KEY1 开关 $IMU 遥测; WK_UP 切换 RAW / SCALED (mg, dps)
- 第 2 页 SYS : KEY1 开关 RGB LED; WK_UP 循环 LED 模式 AUTO/RED/GREEN/BLUE
- 第 3 页 NET : KEY1 立即 NTP 对时; WK_UP 经 TCP 发送 $PING
- 第 4 页 ENV : KEY1 开关 DAC 阶梯输出; WK_UP DAC 手动步进 +512
- 第 5 页 IR  : KEY1 清空统计; WK_UP 冻结/继续 HOLD 动态刷新
- 第 6 页 BUZZ: KEY1 短响 120ms; WK_UP 短响 500ms
- 第 7 页 ZH  : KEY1 切换配色/高亮样式; WK_UP 切换中文示例文本组
- 第 8 页 IMG : KEY1 下一张图片; WK_UP 上一张图片
- 第 9 页 PLAY: KEY1 播放/暂停; WK_UP 下一曲 (内置 TONE/CHORD/STEREO + 自动发现 AUDIO/REC###.WAV)
- 第 10 页 REC: KEY1 开始/停止并保存 AUDIO/REC###.WAV (播放上次录音时按 KEY1 停止); WK_UP 播放最后一段录音
- 遥控器数字键 1..8 直接跳转对应页面；UP/DOWN/LEFT/RIGHT 翻页；VOL+/VOL- 调节 ES8388 音量
- 页脚两行显示: 第 1 行 `K2:< K0:>` 与 `K1:...`，第 2 行 `WK_UP:...`
- 录音文件最长 120 秒，保存在 TF 卡 AUDIO/ 目录；重新进入第 9 页播放时会自动加入播放列表
- 音频输出请使用 3.5mm 耳机或有源音箱；录音输入为板载 MIC

固件启动或运行中插入 TF 卡时会自动读取 pandora.cfg，并比较/刷写:
- wifi_image_1.0.rbl -> W25Q128 0x180000 分区 (约 1MB 起始于 0x180000)
- SYSTEM/FONT/FONT16_U.BIN -> W25Q128 0x200000 分区 (1MB 字库分区)
字库刷写后会校验头部并设置 font_zh 就绪标志；第 7 页显示“字库: 正常/缺失”。

复制前可在电脑上运行:
    python3 scripts/check_sdcard.py
（拷贝完成后可对挂载的 TF 卡目录再运行一次：python3 scripts/check_sdcard.py /media/<user>/<card>）

USMART 风格串口命令行 (USART1, 115200 8N1, 回车换行结束):
  help | status | page <1-10|next|prev>
  vol <0-33|+|-> | play [n] | pause | stop | next | lastrec
  rec [start|stop] | led on|off|auto|red|green|blue
  dac on|off|step | beep [ms] | ntp | ping
  imu on|off|raw|scaled
  说明: WK_UP/KEY1 页面动作均可在命令行中触发；文件删除命令计划后续加入。

字库/图片/音频重新生成（字库和图片需要 Pillow，可选）:
    /usr/bin/python3 scripts/gen_unicode_font.py
    /usr/bin/python3 scripts/gen_pictures.py
    /usr/bin/python3 scripts/gen_audio.py
