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
- 蜂鸣器默认不响；进入第 6 页 (KEY0/KEY2 翻页或遥控器数字 6) 后按 KEY1 或遥控器 PLAY 键短响 120ms

页面与 KEY1 动作:
- 第 1 页 IMU : KEY1 开关 $IMU 遥测输出 (UART/网络)
- 第 2 页 SYS : KEY1 开关 RGB LED
- 第 3 页 NET : KEY1 立即触发 NTP 对时
- 第 4 页 ENV : KEY1 开关 DAC 阶梯输出
- 第 5 页 IR  : KEY1 清空红外接收统计
- 第 6 页 BUZZ: KEY1 短响蜂鸣器 120ms
- KEY0=下一页, KEY2=上一页；遥控器按键翻页/开关 LED 保持原有映射

固件启动或运行中插入 TF 卡时会自动读取 pandora.cfg，并比较/刷写
wifi_image_1.0.rbl 到 W25Q128 的 0x180000 分区。

复制前可在电脑上运行:
    python3 scripts/check_sdcard.py
（拷贝完成后可对挂载的 TF 卡目录再运行一次：python3 scripts/check_sdcard.py /media/<user>/<card>）
