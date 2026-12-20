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

网络行为:
- IPv4: DHCPv4 自动获取地址/网关/DNS
- IPv6: SLAAC (接收 Router Advertisement) 自动获取全局地址和默认路由
- 域名目标: 优先查询 AAAA 并尝试 IPv6 TCP；无 AAAA 时自动回退 A (IPv4)
- 目标为 IPv4/IPv6 字面量时跳过 DNS
- 屏幕第 3 页显示 WiFi/State/SSID/Host/Port/Target/IPv4/IPv6/MAC/TX

固件启动或运行中插入 TF 卡时会自动读取 pandora.cfg，并比较/刷写
wifi_image_1.0.rbl 到 W25Q128 的 0x180000 分区。

复制前可在电脑上运行:
    python3 scripts/check_sdcard.py
（拷贝完成后可对挂载的 TF 卡目录再运行一次：python3 scripts/check_sdcard.py /media/<user>/<card>）
